//! The window edges Android covers: system bars, display cutout, soft keyboard.
//!
//! Android 15 and later draw an app that targets SDK 35+ edge to edge, whatever
//! its manifest says. `AndroidApp::content_rect()` is then the whole window, so
//! the insets come from the decor view's `WindowInsets`. Android delivers their
//! changes to Java views only, and this app has no Java code: [`InsetWatch`]
//! says when to look again.

use std::time::Duration;

use thegn_gfx::pacing::Instant;

/// How often to look while a change is under way.
// mechanism: follows the keyboard animation without a read per frame
const SETTLING: Duration = Duration::from_millis(50);
/// How often to look otherwise.
// mechanism: the wake rate while a keyboard can be dismissed unseen
const STEADY: Duration = Duration::from_millis(250);
/// How long a change may take to arrive after the event that caused it.
// mechanism: longer than the platform animations it waits for
const SETTLE: Duration = Duration::from_secs(1);

/// When to read the insets. The event loop owns the waiting: it reads when
/// [`Self::due`] says so and adds [`Self::deadline`] to its own.
#[derive(Debug, Default)]
pub struct InsetWatch {
    last: Option<Instant>,
    settle_until: Option<Instant>,
    /// The loop woke since the last read, but too soon after it to read again.
    skipped: bool,
    failed: bool,
}

impl InsetWatch {
    /// Something that moves the insets happened: a new or resized window, or
    /// the keyboard asked to show or hide.
    pub fn expect_change(&mut self, now: Instant) {
        self.last = None;
        self.settle_until = Some(now + SETTLE);
    }

    /// The loop is awake: whether to read now.
    pub fn due(&mut self, now: Instant) -> bool {
        let due = self.last.is_none_or(|t| now >= t + self.interval(now));
        if due {
            self.last = Some(now);
        }
        self.skipped = !due;
        due
    }

    /// When the loop has to wake for the next read. `keyboard`: the soft
    /// keyboard may be up, and the user can dismiss it without any event
    /// reaching the app. With no keyboard and nothing pending there is none.
    pub fn deadline(&self, now: Instant, keyboard: bool) -> Option<Instant> {
        let last = self.last?;
        (keyboard || self.skipped || self.settling(now)).then(|| last + self.interval(now))
    }

    /// A read failed: whether to log it. Only the first is, since the reads
    /// repeat.
    pub fn first_failure(&mut self) -> bool {
        !std::mem::replace(&mut self.failed, true)
    }

    fn settling(&self, now: Instant) -> bool {
        self.settle_until.is_some_and(|t| now < t)
    }

    fn interval(&self, now: Instant) -> Duration {
        if self.settling(now) { SETTLING } else { STEADY }
    }
}

/// The insets of the activity's window, physical px. `None` while its view is
/// not attached to a window.
#[cfg(target_os = "android")]
pub fn read(
    app: &winit::platform::android::activity::AndroidApp,
) -> Result<Option<crate::layout::Insets>, String> {
    use super::clipboard::android::{Value, with_env};

    let activity = app.activity_as_ptr().cast();
    with_env(app.vm_as_ptr().cast(), |env| {
        let window = env.call_object(activity, c"getWindow", c"()Landroid/view/Window;", &[])?;
        let decor = env.call_object(window, c"getDecorView", c"()Landroid/view/View;", &[])?;
        let insets = env.call_object(
            decor,
            c"getRootWindowInsets",
            c"()Landroid/view/WindowInsets;",
            &[],
        )?;
        if insets.is_null() {
            return Ok(None);
        }
        // API 30 and later.
        let by_type = || -> Result<[i32; 4], String> {
            let class = c"android/view/WindowInsets$Type";
            let types = env.call_static_int(class, c"systemBars")?
                | env.call_static_int(class, c"displayCutout")?
                | env.call_static_int(class, c"ime")?;
            let edges = env.call_object(
                insets,
                c"getInsets",
                c"(I)Landroid/graphics/Insets;",
                &[Value { int: types }],
            )?;
            Ok([
                env.int_field(edges, c"left")?,
                env.int_field(edges, c"top")?,
                env.int_field(edges, c"right")?,
                env.int_field(edges, c"bottom")?,
            ])
        };
        // Before that the "system window" insets include the keyboard, given
        // the manifest's `adjustResize`.
        let [left, top, right, bottom] = by_type().or_else(|_| {
            Ok::<_, String>([
                env.call_int(insets, c"getSystemWindowInsetLeft")?,
                env.call_int(insets, c"getSystemWindowInsetTop")?,
                env.call_int(insets, c"getSystemWindowInsetRight")?,
                env.call_int(insets, c"getSystemWindowInsetBottom")?,
            ])
        })?;
        Ok(Some(crate::layout::Insets {
            left: left as f32,
            top: top as f32,
            right: right as f32,
            bottom: bottom as f32,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn an_idle_window_without_a_keyboard_schedules_no_wake() {
        let t = Instant::now();
        let mut w = InsetWatch::default();
        w.expect_change(t);
        assert!(w.due(t), "a new window is read at once");
        assert_eq!(w.deadline(t, false), Some(t + SETTLING));
        let settled = t + SETTLE;
        assert!(w.due(settled));
        assert_eq!(w.deadline(settled, false), None);
    }

    #[test]
    fn a_keyboard_that_may_be_up_is_watched_slowly() {
        let t = Instant::now();
        let mut w = InsetWatch::default();
        assert!(w.due(t));
        assert_eq!(w.deadline(t, true), Some(t + STEADY));
        assert!(w.due(t + STEADY));
    }

    #[test]
    fn a_wake_too_soon_to_read_is_read_later_not_lost() {
        let t = Instant::now();
        let mut w = InsetWatch::default();
        assert!(w.due(t));
        assert_eq!(w.deadline(t, false), None);
        assert!(!w.due(t + MS), "output must not cause a read per frame");
        assert_eq!(w.deadline(t + MS, false), Some(t + STEADY));
        assert!(w.due(t + STEADY));
        assert_eq!(w.deadline(t + STEADY, false), None);
    }

    #[test]
    fn a_repeated_failure_is_logged_once() {
        let mut w = InsetWatch::default();
        assert!(w.first_failure());
        assert!(!w.first_failure());
    }

    #[test]
    fn a_keyboard_request_is_read_without_waiting() {
        let t = Instant::now();
        let mut w = InsetWatch::default();
        assert!(w.due(t));
        w.expect_change(t + MS);
        assert!(w.due(t + MS));
        assert!(w.due(t + MS + SETTLING));
    }
}
