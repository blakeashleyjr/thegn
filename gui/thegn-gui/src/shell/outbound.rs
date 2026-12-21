//! What the shell does for the page beyond drawing: open a link in the
//! system browser, and (browser build) write the clipboard.
//!
//! The app decides *whether* a URL may be opened (`app::links::vet_url`); this
//! module re-checks it before acting, because a launcher given a bad string
//! is the worst place to find out.

use crate::app::links::vet_url;

fn guard(url: &str) -> Result<(), String> {
    vet_url(url, None)
        .map(|_| ())
        .map_err(|why| why.to_string())
}

/// Open `url` in the system browser (the desktop opener).
#[cfg(not(target_arch = "wasm32"))]
pub fn open_url(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    guard(url)?;
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else {
        ("xdg-open", vec![url])
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    // The opener owns nothing we need, but a dropped child is a zombie: a
    // named thread waits for it.
    std::thread::Builder::new()
        .name("thegn-gui-open".into())
        .spawn(move || {
            if let Err(e) = child.wait() {
                log::debug!("link opener: {e}");
            }
        })
        .map_err(|e| format!("could not wait for {program}: {e}"))?;
    Ok(())
}

/// Open `url` in a new tab, without giving the page an opener handle.
#[cfg(target_arch = "wasm32")]
pub fn open_url(url: &str) -> Result<(), String> {
    guard(url)?;
    let window = web_sys::window().ok_or("no window")?;
    window
        .open_with_url_and_target_and_features(url, "_blank", "noopener,noreferrer")
        .map_err(|e| format!("{e:?}"))?;
    Ok(())
}

/// `navigator.clipboard.writeText(text)`; `Err` with a short reason when the
/// browser refuses (no permission, no user gesture, insecure context).
#[cfg(target_arch = "wasm32")]
pub async fn write_clipboard(text: &str) -> Result<(), String> {
    use wasm_bindgen::JsCast;

    let nav = web_sys::window().ok_or("no window")?.navigator();
    let clip = js_sys::Reflect::get(&nav, &"clipboard".into()).map_err(|_| "no clipboard API")?;
    if clip.is_undefined() {
        return Err("no clipboard API (needs a secure context)".into());
    }
    let write = js_sys::Reflect::get(&clip, &"writeText".into()).map_err(|_| "no writeText")?;
    let write: js_sys::Function = write
        .dyn_into()
        .map_err(|_| "writeText is not a function")?;
    let promise: js_sys::Promise = write
        .call1(&clip, &text.into())
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a promise")?;
    match wasm_bindgen_futures::JsFuture::from(promise).await {
        Ok(_) => Ok(()),
        Err(e) => Err(js_sys::Reflect::get(&e, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| "permission denied".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_refuses_what_the_app_would_have() {
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "-oProxyCommand=x",
            "https://a.b/\u{202E}",
            "",
        ] {
            assert!(guard(bad).is_err(), "{bad:?}");
        }
        assert!(guard("https://thegn.dev/").is_ok());
    }
}
