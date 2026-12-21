//! One call into plugin code: a fresh store with its limits, on a thread of
//! its own.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use wasmtime::component::{HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, ResourceLimiter, Store, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use crate::bindings::javal_env::plugin::{logging, types};
use crate::stderr::Tail;
use crate::{Call, CodeError, Level, LogLine, MAX_LOG_LINES, MAX_MEMORY, TIME_LIMIT};

/// How often running code is checked against its deadline.
const TICK: Duration = Duration::from_millis(50);
/// Bytes one call may move from the sandbox into our memory. Without it, a
/// list could name the same large text a million times.
const MAX_TRANSFER: usize = 16 * 1024 * 1024;
/// Open streams, timers and the like one call may hold.
const MAX_HANDLES: usize = 1000;
/// Longest log line or error text kept.
const MAX_TEXT: usize = 1000;
/// Rough size of a table element, to count tables as memory.
const TABLE_ELEMENT: usize = 16;

/// Everything one call can touch.
pub struct Sandbox {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: Limits,
    log: Vec<LogLine>,
    dropped: usize,
}

impl Sandbox {
    fn new(stderr: Tail) -> Self {
        let mut table = ResourceTable::new();
        table.set_max_capacity(MAX_HANDLES);
        // The builder's defaults share nothing: no files, arguments,
        // environment or standard streams, and every address is refused.
        let wasi = WasiCtx::builder()
            .stderr(stderr)
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .max_random_size(64 * 1024)
            .build();
        Self {
            wasi,
            table,
            limits: Limits::default(),
            log: Vec::new(),
            dropped: 0,
        }
    }
}

impl WasiView for Sandbox {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl types::Host for Sandbox {}

impl logging::Host for Sandbox {
    fn log(&mut self, level: logging::Level, text: String) {
        if self.log.len() >= MAX_LOG_LINES {
            self.dropped += 1;
            return;
        }
        self.log.push(LogLine {
            level: match level {
                logging::Level::Debug => Level::Debug,
                logging::Level::Info => Level::Info,
                logging::Level::Warn => Level::Warn,
                logging::Level::Error => Level::Error,
            },
            text: one_line(&text),
        });
    }
}

/// Text from a plugin, made safe to print: one line, limited length.
fn one_line(text: &str) -> String {
    let mut out: String = text
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect();
    if text.trim().chars().nth(MAX_TEXT).is_some() {
        out.push('…');
    }
    out
}

/// Counts memory over every memory and table of the call, since a component
/// may hold many.
#[derive(Default)]
struct Limits {
    used: usize,
    refused: bool,
}

impl Limits {
    fn grow(&mut self, bytes: usize) -> bool {
        match self.used.checked_add(bytes) {
            Some(total) if total <= MAX_MEMORY => {
                self.used = total;
                true
            }
            _ => {
                self.refused = true;
                false
            }
        }
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(self.grow(desired.saturating_sub(current)))
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let elements = desired.saturating_sub(current);
        Ok(self.grow(elements.saturating_mul(TABLE_ELEMENT)))
    }

    fn instances(&self) -> usize {
        100
    }

    fn tables(&self) -> usize {
        100
    }

    fn memories(&self) -> usize {
        10
    }
}

/// Offer the sandbox's imports: WASI 0.2 (with nothing behind files and
/// sockets) and our log.
pub fn link(linker: &mut Linker<Sandbox>) -> wasmtime::Result<()> {
    wasmtime_wasi::p2::add_to_linker_async(linker)?;
    types::add_to_linker::<_, HasSelf<_>>(linker, |s| s)?;
    logging::add_to_linker::<_, HasSelf<_>>(linker, |s| s)
}

/// Run `f` in a fresh sandbox and wait for it. `f` returns the hook's own
/// result inside Wasmtime's.
///
/// It gets its own thread and event loop: callers may be on the daemon's
/// blocking threads or on none, and nothing the code does can hold up the
/// daemon's own work.
pub fn call<T: Send>(
    engine: &Engine,
    f: impl AsyncFnOnce(&mut Store<Sandbox>) -> wasmtime::Result<Result<T, String>> + Send,
) -> Call<T> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("plugin-code".to_owned())
            .spawn_scoped(scope, || call_here(engine, f));
        match worker.map(std::thread::ScopedJoinHandle::join) {
            Ok(Ok(call)) => call,
            Ok(Err(_)) => failed("the sandbox stopped unexpectedly".to_owned()),
            Err(e) => failed(format!("starting a thread: {e}")),
        }
    })
}

fn failed<T>(message: String) -> Call<T> {
    Call {
        result: Err(CodeError::Failed(message)),
        log: Vec::new(),
    }
}

fn call_here<T>(
    engine: &Engine,
    f: impl AsyncFnOnce(&mut Store<Sandbox>) -> wasmtime::Result<Result<T, String>>,
) -> Call<T> {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return failed(format!("starting the event loop: {e}")),
    };
    let stderr = Tail::default();
    let mut store = Store::new(engine, Sandbox::new(stderr.clone()));
    store.limiter(|s| &mut s.limits);
    store.set_hostcall_fuel(MAX_TRANSFER);
    // Two guards share one deadline: the ticks stop code that computes, the
    // timeout stops code that waits (sleeps) inside a host call.
    let deadline = Instant::now() + TIME_LIMIT;
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(move |_| {
        Ok(if Instant::now() >= deadline {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(1)
        })
    });
    let result = with_ticks(engine, || {
        runtime.block_on(async { tokio::time::timeout(TIME_LIMIT, f(&mut store)).await })
    });
    let late = Instant::now() >= deadline;
    let sandbox = store.into_data();
    let mut log = sandbox.log;
    if sandbox.dropped > 0 {
        log.push(LogLine {
            level: Level::Warn,
            text: format!("{} more log lines were dropped", sandbox.dropped),
        });
    }
    let result = match result {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(message))) => Err(CodeError::Refused(match one_line(&message) {
            m if m.is_empty() => "the plugin gave no reason".to_owned(),
            m => m,
        })),
        Err(_) => Err(CodeError::Failed(too_slow())),
        Ok(Err(_)) if late => Err(CodeError::Failed(too_slow())),
        Ok(Err(e)) => Err(CodeError::Failed(crash_text(
            &e,
            sandbox.limits.refused,
            &stderr.text(),
        ))),
    };
    Call { result, log }
}

fn too_slow() -> String {
    format!("it took longer than {} seconds", TIME_LIMIT.as_secs())
}

/// Why the code crashed: the memory limit, else what it printed (a Rust
/// panic message, say), else Wasmtime's reason.
fn crash_text(e: &wasmtime::Error, out_of_memory: bool, stderr: &str) -> String {
    if out_of_memory {
        return format!(
            "it needed more than {} MiB of memory",
            MAX_MEMORY / (1024 * 1024)
        );
    }
    let printed = one_line(stderr);
    if printed.is_empty() {
        one_line(&format!("{e:#}"))
    } else {
        printed
    }
}

/// Advance the engine's epoch every [`TICK`] while `f` runs, from a thread
/// that ends with it.
fn with_ticks<T>(engine: &Engine, f: impl FnOnce() -> T) -> T {
    let (running, done) = mpsc::channel::<()>();
    let ticked = engine.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while done.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
                ticked.increment_epoch();
            }
        });
        // Moved in, so it is dropped (and the thread ends) also on a panic.
        let _running = running;
        f()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_counted_over_all_memories() {
        let mut l = Limits::default();
        assert!(l.memory_growing(0, MAX_MEMORY / 2, None).expect("ok"));
        assert!(!l.refused);
        assert!(!l.memory_growing(0, MAX_MEMORY, None).expect("ok"));
        assert!(l.refused);
        assert!(l.memory_growing(0, MAX_MEMORY / 2, None).expect("ok"));
        assert!(!l.table_growing(0, 1, None).expect("ok"));
    }

    #[test]
    fn plugin_text_becomes_one_short_line() {
        assert_eq!(one_line(" a\n\u{1b}[31mb "), "a  [31mb");
        assert_eq!(one_line(&"é".repeat(2000)).chars().count(), MAX_TEXT + 1);
    }
}
