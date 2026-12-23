//! The window comes and goes: closed into the tray it is destroyed, because
//! its web view takes far more memory than everything else in the app, and
//! opening makes a new one.

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, WebviewWindowBuilder};
use tracing::warn;

use crate::{Logs, MetricsFeed};

const LABEL: &str = "main";

/// What the next window needs to know from the last one.
#[derive(Debug, Default)]
pub struct Kept {
    /// Size when it was closed, and whether it was maximized.
    size: StdMutex<Option<(LogicalSize<f64>, bool)>>,
    /// Calls of the page that are not answered yet.
    calls: AtomicUsize,
    /// A message for the page that loads next.
    notice: StdMutex<Option<Notice>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Notice {
    kind: &'static str,
    text: String,
}

/// Counts a call of the page until dropped.
pub struct Call<'a>(&'a Kept);

impl Kept {
    pub fn call(&self) -> Call<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Call(self)
    }

    pub fn take_notice(&self) -> Option<Notice> {
        self.notice.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Bring the window to the front, making it if there is none.
pub fn show(app: &AppHandle) {
    app.state::<MetricsFeed>().start(app);
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // On its own task: made inside an event handler, a web view blocks
    // Windows for good.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = open(&app) {
            // Also when a second click was faster.
            warn!(error = %e, "opening the window");
        }
    });
}

fn open(app: &AppHandle) -> tauri::Result<()> {
    let Some(config) = app.config().app.windows.iter().find(|w| w.label == LABEL) else {
        return Err(tauri::Error::WindowNotFound);
    };
    let kept = app.state::<Kept>();
    let mut b = WebviewWindowBuilder::from_config(app, config)?;
    if let Some((size, maximized)) = *kept.size.lock().unwrap_or_else(|e| e.into_inner()) {
        b = b.inner_size(size.width, size.height).maximized(maximized);
    }
    b.build()?.set_focus()
}

/// The user closed the window into the tray. Returns whether it may be
/// destroyed; with work of the page under way it is only hidden, so the page
/// can finish and say how it went.
pub fn closed(window: &tauri::Window) -> bool {
    let app = window.app_handle();
    app.state::<MetricsFeed>().stop();
    let kept = app.state::<Kept>();
    if kept.calls.load(Ordering::SeqCst) > 0 {
        let _ = window.hide();
        return false;
    }
    app.state::<Logs>().clear();
    // A minimized window has no size worth keeping.
    if let (Ok(false), Ok(size), Ok(scale), Ok(maximized)) = (
        window.is_minimized(),
        window.inner_size(),
        window.scale_factor(),
        window.is_maximized(),
    ) {
        let mut last = kept.size.lock().unwrap_or_else(|e| e.into_inner());
        // The size to go back to from maximized is the one before it.
        let size = match *last {
            Some((before, _)) if maximized => before,
            _ => size.to_logical(scale),
        };
        *last = Some((size, maximized));
    }
    true
}

/// Show the window with an error in it.
pub fn show_error(app: &AppHandle, text: String) {
    let notice = Notice {
        kind: "error",
        text,
    };
    if app.get_webview_window(LABEL).is_some() {
        let _ = app.emit("app://notice", notice);
    } else {
        let kept = app.state::<Kept>();
        *kept.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice);
    }
    show(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_are_counted_until_answered() {
        let k = Kept::default();
        let a = k.call();
        let b = k.call();
        assert_eq!(k.calls.load(Ordering::SeqCst), 2);
        drop(a);
        drop(b);
        assert_eq!(k.calls.load(Ordering::SeqCst), 0);
    }
}
