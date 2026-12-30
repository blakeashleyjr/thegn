//! The window edges Android covers: system bars, display cutout, soft keyboard.
//!
//! Android 15 and later draw an app that targets SDK 35+ edge to edge, whatever
//! its manifest says. `AndroidApp::content_rect()` is then the whole window, so
//! the insets come from `WindowInsets`. Android reports those to views only, on
//! its UI thread: `ThegnActivity` listens there and hands the numbers to
//! [`Relay`], which posts each change to the event loop. The post wakes an idle
//! loop, so nothing polls and no view is touched from the loop's thread.

use crate::layout::Insets;

/// Delivers a change to the event loop. Called on the UI thread: must not block.
type Forward = Box<dyn Fn(Insets) + Send>;

/// The latest insets, and where changes go once the event loop exists.
struct Relay {
    latest: Option<Insets>,
    forward: Option<Forward>,
}

impl Relay {
    const fn new() -> Self {
        Self {
            latest: None,
            forward: None,
        }
    }

    /// The platform reported `insets`. Repeats are dropped.
    fn report(&mut self, insets: Insets) {
        if self.latest == Some(insets) {
            return;
        }
        self.latest = Some(insets);
        if let Some(forward) = &self.forward {
            forward(insets);
        }
    }

    /// Send changes to `forward`, starting with what was reported before now.
    fn connect(&mut self, forward: Forward) {
        if let Some(insets) = self.latest {
            forward(insets);
        }
        self.forward = Some(forward);
    }
}

#[cfg(target_os = "android")]
pub use android::connect;

#[cfg(target_os = "android")]
mod android {
    use std::ffi::c_void;
    use std::sync::{Mutex, PoisonError};

    use winit::event_loop::EventLoopProxy;

    use super::{Insets, Relay};
    use crate::shell::UserEvent;

    /// One activity runs per process, so one relay does.
    static RELAY: Mutex<Relay> = Mutex::new(Relay::new());

    /// Post inset changes to the event loop behind `proxy`.
    pub fn connect(proxy: EventLoopProxy<UserEvent>) {
        RELAY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .connect(Box::new(move |insets| {
                // best-effort: the loop is gone only while exiting.
                let _ = proxy.send_event(UserEvent::Insets(insets));
            }));
    }

    /// `ThegnActivity.insetsChanged`, on the UI thread. The two leading
    /// arguments are the JNI environment and the class, both unused.
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub extern "system" fn Java_dev_thegn_mobile_ThegnActivity_insetsChanged(
        _env: *mut c_void,
        _class: *mut c_void,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) {
        RELAY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .report(Insets {
                left: left as f32,
                top: top as f32,
                right: right as f32,
                bottom: bottom as f32,
            });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use thegn_gfx::pacing::{FramePacer, Instant};

    use super::*;
    use crate::app::{App, UiEvent};
    use crate::layout::safe_area;
    use crate::loop_core::LoopCore;
    use crate::theme::Theme;

    fn bars(bottom: f32) -> Insets {
        Insets {
            top: 63.0,
            bottom,
            ..Insets::default()
        }
    }

    /// No keyboard permission, no resize, no timer: only the report wakes the
    /// loop, and one frame with the new layout follows.
    #[test]
    fn an_inset_change_wakes_an_idle_app_and_lays_it_out_again() {
        let mut app = App::new(Theme::default(), true);
        app.update(UiEvent::Resized {
            width: 1080,
            height: 2400,
        });
        let mut core = LoopCore::new(FramePacer::default());
        let (tx, rx) = mpsc::channel();
        let mut relay = Relay::new();
        relay.connect(Box::new(move |insets| tx.send(insets).unwrap()));

        let now = Instant::now();
        let idle = core.wake_plan(now, [None]);
        assert!(!idle.redraw && idle.until.is_none(), "the loop is blocked");
        assert!(rx.try_recv().is_err());

        std::thread::spawn(move || relay.report(bars(126.0)))
            .join()
            .unwrap();
        let insets = rx.try_recv().expect("the change is posted to the loop");
        app.update(UiEvent::Insets(insets));
        core.geometry();
        assert!(core.wake_plan(now, [None]).redraw);
        assert_eq!(
            app.layout().window,
            safe_area((1080.0, 2400.0), bars(126.0))
        );
    }

    #[test]
    fn repeated_insets_do_not_wake_the_loop() {
        let (tx, rx) = mpsc::channel();
        let mut relay = Relay::new();
        relay.connect(Box::new(move |insets| tx.send(insets).unwrap()));
        for bottom in [126.0, 126.0, 840.0, 840.0, 126.0] {
            relay.report(bars(bottom));
        }
        let seen: Vec<Insets> = rx.try_iter().collect();
        assert_eq!(seen, [bars(126.0), bars(840.0), bars(126.0)]);
    }

    #[test]
    fn insets_reported_before_the_loop_exists_are_delivered_on_connect() {
        let (tx, rx) = mpsc::channel();
        let mut relay = Relay::new();
        relay.report(bars(126.0));
        relay.report(bars(840.0));
        relay.connect(Box::new(move |insets| tx.send(insets).unwrap()));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [bars(840.0)]);
    }
}
