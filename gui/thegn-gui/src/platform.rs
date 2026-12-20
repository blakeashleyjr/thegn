//! The two things the network drivers need from a platform: a timer future
//! and a way to start a local task. Everything else in the drivers is
//! runtime-agnostic (`futures` channels and combinators).
//!
//! - Native: the drivers run on the `thegn-gui-net` thread inside a tokio
//!   current-thread runtime and a `LocalSet`, so `spawn` is
//!   `tokio::task::spawn_local` and `sleep` is `tokio::time::sleep`.
//! - Web: there is one thread; `spawn` is `wasm_bindgen_futures::spawn_local`
//!   and `sleep` is a `setTimeout` promise.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// A task that runs on the driver's (single) thread.
pub type LocalTask = Pin<Box<dyn Future<Output = ()> + 'static>>;

/// Start `task` on the current driver thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(task: LocalTask) {
    // The join handle is not needed: tasks end on their own or on shutdown.
    drop(tokio::task::spawn_local(task));
}

/// Start `task` on the browser's event loop.
#[cfg(target_arch = "wasm32")]
pub fn spawn(task: LocalTask) {
    wasm_bindgen_futures::spawn_local(task);
}

/// Resolve after `d`.
#[cfg(not(target_arch = "wasm32"))]
pub fn sleep(d: Duration) -> impl Future<Output = ()> {
    tokio::time::sleep(d)
}

/// Resolve after `d` (a `setTimeout` promise).
#[cfg(target_arch = "wasm32")]
pub fn sleep(d: Duration) -> impl Future<Output = ()> {
    let ms = d.as_millis().min(i32::MAX as u128) as i32;
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(w) = web_sys::window() {
            // best-effort: a failed timer registration resolves never; the
            // caller's loop is then simply parked.
            let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    async move {
        // best-effort: a rejected timer is treated as elapsed.
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }
}
