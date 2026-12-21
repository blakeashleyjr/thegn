//! Native mobile entry points. Platform packaging calls these exported
//! functions after the OS has completed its application bootstrap.

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: winit::platform::android::activity::AndroidApp) {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let options = crate::shell::Options {
        demo: true,
        banner: Some("Demo mode: fake data, no daemon.".into()),
        ..Default::default()
    };
    if let Err(error) = crate::shell::run_android(options, app) {
        log::error!("Android shell failed: {error}");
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
