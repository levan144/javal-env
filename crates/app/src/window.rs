//! The window comes and goes. Closed into the tray it is hidden first, so
//! that coming right back finds everything as it was, and destroyed after a
//! while, because its web view takes far more memory than everything else
//! in the app. Opening then makes a new one.

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, WebviewWindowBuilder};
use tracing::warn;

use crate::{Logs, MetricsFeed};

const LABEL: &str = "main";

/// How long a closed window stays in memory.
const LINGER: Duration = Duration::from_secs(5 * 60);

/// What outlives the page.
#[derive(Debug, Default)]
pub struct Kept {
    /// Size when it was closed, and whether it was maximized.
    size: StdMutex<Option<(LogicalSize<f64>, bool)>>,
    /// Destroys the closed window later.
    ending: StdMutex<Option<JoinHandle<()>>>,
    /// Calls of the page that are not answered yet.
    calls: AtomicUsize,
    notices: StdMutex<Notices>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    kind: &'static str,
    text: String,
}

/// Messages wait here until a page listens.
#[derive(Debug, Default)]
struct Notices {
    listening: bool,
    waiting: Option<Notice>,
}

/// Counts a call of the page until dropped.
pub struct Call<'a>(&'a Kept);

impl Kept {
    pub fn call(&self) -> Call<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Call(self)
    }

    /// The page listens from now on. Returns a message from before.
    pub fn listen(&self) -> Option<Notice> {
        let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
        n.listening = true;
        n.waiting.take()
    }

    fn page_gone(&self) {
        let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
        n.listening = false;
    }

    /// `notice` again when a page can be told now; otherwise it waits.
    fn tell(&self, notice: Notice) -> Option<Notice> {
        let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
        if n.listening {
            return Some(notice);
        }
        n.waiting = Some(notice);
        None
    }

    fn stay(&self) {
        let mut ending = self.ending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = ending.take() {
            task.abort();
        }
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Bring the window to the front, making it if there is none.
pub fn show(app: &AppHandle) {
    app.state::<Kept>().stay();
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

/// Make the first window. Without one the app would run unseen.
pub fn first(app: &AppHandle) -> tauri::Result<()> {
    app.state::<MetricsFeed>().start(app);
    open(app)
}

fn open(app: &AppHandle) -> tauri::Result<()> {
    let Some(config) = app.config().app.windows.iter().find(|w| w.label == LABEL) else {
        return Err(tauri::Error::WindowNotFound);
    };
    let last = *app
        .state::<Kept>()
        .size
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut b = WebviewWindowBuilder::from_config(app, config)?;
    if let Some((size, maximized)) = last {
        b = b.inner_size(size.width, size.height).maximized(maximized);
    }
    b.build()?.set_focus()
}

/// The user closed the window into the tray.
pub fn close(window: &tauri::Window) {
    let app = window.app_handle();
    app.state::<MetricsFeed>().stop();
    remember_size(window);
    let _ = window.hide();
    let kept = app.state::<Kept>();
    kept.stay();
    let app = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let kept = app.state::<Kept>();
        loop {
            tokio::time::sleep(LINGER).await;
            // The page still has to report how something went.
            if kept.calls.load(Ordering::SeqCst) == 0 {
                break;
            }
        }
        // Clicks on the tray come on this thread too, so none comes between
        // the last look and the end.
        let on_main = app.clone();
        let _ = app.run_on_main_thread(move || end(&on_main));
    });
    *kept.ending.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
}

/// Destroy the closed window, unless it was opened again.
fn end(app: &AppHandle) {
    let kept = app.state::<Kept>();
    let ending = kept.ending.lock().unwrap_or_else(|e| e.into_inner()).take();
    if ending.is_none() {
        return;
    }
    app.state::<Logs>().clear();
    kept.page_gone();
    if let Some(w) = app.get_webview_window(LABEL)
        && let Err(e) = w.destroy()
    {
        warn!(error = %e, "destroying the closed window");
    }
}

fn remember_size(window: &tauri::Window) {
    // A minimized window has no size worth keeping.
    if let (Ok(false), Ok(size), Ok(scale), Ok(maximized)) = (
        window.is_minimized(),
        window.inner_size(),
        window.scale_factor(),
        window.is_maximized(),
    ) {
        let kept = window.state::<Kept>();
        let mut last = kept.size.lock().unwrap_or_else(|e| e.into_inner());
        // The size to go back to from maximized is the one before it.
        let size = match *last {
            Some((before, _)) if maximized => before,
            _ => size.to_logical(scale),
        };
        *last = Some((size, maximized));
    }
}

/// Show the window with an error in it.
pub fn show_error(app: &AppHandle, text: String) {
    let kind = "error";
    if let Some(notice) = app.state::<Kept>().tell(Notice { kind, text }) {
        let _ = app.emit("app://notice", notice);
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

    #[test]
    fn notices_wait_for_a_page_that_listens() {
        let k = Kept::default();
        let n = |text: &str| Notice {
            kind: "error",
            text: text.into(),
        };
        assert_eq!(k.tell(n("a")), None);
        assert_eq!(k.listen(), Some(n("a")));
        assert_eq!(k.tell(n("b")), Some(n("b")));
        k.page_gone();
        assert_eq!(k.tell(n("c")), None);
        assert_eq!(k.listen(), Some(n("c")));
        assert_eq!(k.listen(), None);
    }
}
