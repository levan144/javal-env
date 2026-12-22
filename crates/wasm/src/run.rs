//! One call into plugin code: a fresh store with its limits, on a thread of
//! its own.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use javal_env_core::plugin::Secrets;
use wasmtime::component::{HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, ResourceLimiter, Store, UpdateDeadline};
use wasmtime_wasi::sockets::SocketAddrUse;
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxView, WasiView};

use crate::bindings::javal_env::plugin::{logging, programs, types};
use crate::stderr::Tail;
use crate::{Access, Budget, Call, CodeError, Level, LogLine, MAX_LOG_LINES, MAX_MEMORY, Programs};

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
    secrets: Secrets,
    programs: Option<Arc<dyn Programs>>,
    budget: Budget,
    log: Vec<LogLine>,
    dropped: usize,
}

impl Sandbox {
    fn new(
        stderr: Tail,
        secrets: Secrets,
        access: &Access,
        budget: Budget,
    ) -> Result<Self, String> {
        let mut table = ResourceTable::new();
        table.set_max_capacity(MAX_HANDLES);
        // The builder's defaults share nothing: no files, arguments,
        // environment or standard streams, and every address is refused.
        let mut wasi = WasiCtx::builder();
        wasi.stderr(stderr)
            .allow_tcp(!access.ports.is_empty())
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .max_random_size(64 * 1024);
        let ports = access.ports.clone();
        wasi.socket_addr_check(move |addr, usage| {
            let ok = may_use(&ports, addr, usage);
            Box::pin(async move { ok })
        });
        let folders = [
            (&access.state, "/state", FsPerms::ReadWrite),
            (&access.plugin, "/plugin", FsPerms::ReadOnly),
        ];
        for (dir, name, perms) in folders {
            if let Some(dir) = dir {
                wasi.preopened_dir(dir, name, perms)
                    .map_err(|e| format!("opening {}: {e:#}", dir.display()))?;
            }
        }
        Ok(Self {
            wasi: wasi.build(),
            table,
            limits: Limits::default(),
            secrets,
            programs: access.programs.clone(),
            budget,
            log: Vec::new(),
            dropped: 0,
        })
    }
}

/// Connections to `ports` on 127.0.0.1 and nothing else. Connecting binds a
/// local address first, which WASI asks about as a bind to any free port;
/// that alone lets nobody in, since listening is refused.
fn may_use(ports: &[u16], addr: SocketAddr, usage: SocketAddrUse) -> bool {
    match usage {
        SocketAddrUse::TcpConnect => {
            addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) && ports.contains(&addr.port())
        }
        SocketAddrUse::TcpBind => addr.port() == 0,
        _ => false,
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
            text: self.secrets.one_line(&text, MAX_TEXT),
        });
    }
}

impl programs::Host for Sandbox {
    async fn run(
        &mut self,
        program: String,
        args: Vec<String>,
    ) -> Result<programs::Output, String> {
        let Some(programs) = &self.programs else {
            return Err("this hook cannot run programs".to_owned());
        };
        let out = programs.run(&program, &args, self.budget.left()).await?;
        Ok(programs::Output {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }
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

/// Offer the sandbox's imports: WASI 0.2 (with only what [`Access`] names
/// behind files and sockets), our log and programs.
pub fn link(linker: &mut Linker<Sandbox>) -> wasmtime::Result<()> {
    wasmtime_wasi::p2::add_to_linker_async(linker)?;
    types::add_to_linker::<_, HasSelf<_>>(linker, |s| s)?;
    logging::add_to_linker::<_, HasSelf<_>>(linker, |s| s)?;
    programs::add_to_linker::<_, HasSelf<_>>(linker, |s| s)
}

/// Run `f` in a fresh sandbox and wait for it. `f` returns the hook's own
/// result inside Wasmtime's.
///
/// It gets its own thread and event loop: callers may be on the daemon's
/// blocking threads or on none, and nothing the code does can hold up the
/// daemon's own work.
pub fn call<T: Send>(
    engine: &Engine,
    secrets: &Secrets,
    access: &Access,
    budget: Budget,
    f: impl AsyncFnOnce(&mut Store<Sandbox>) -> wasmtime::Result<Result<T, String>> + Send,
) -> Call<T> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("plugin-code".to_owned())
            .spawn_scoped(scope, || call_here(engine, secrets, access, budget, f));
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
    secrets: &Secrets,
    access: &Access,
    budget: Budget,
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
    let sandbox = match Sandbox::new(stderr.clone(), secrets.clone(), access, budget) {
        Ok(s) => s,
        Err(e) => return failed(e),
    };
    let deadline = budget.deadline;
    let mut store = Store::new(engine, sandbox);
    store.limiter(|s| &mut s.limits);
    store.set_hostcall_fuel(MAX_TRANSFER);
    // Two guards share one deadline: the ticks stop code that computes, the
    // timeout stops code that waits (sleeps) inside a host call.
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(move |_| {
        Ok(if Instant::now() >= deadline {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(1)
        })
    });
    let result = with_ticks(engine, || {
        runtime.block_on(async { tokio::time::timeout_at(deadline.into(), f(&mut store)).await })
    });
    // A file the plugin opened may block (a pipe, say): not waited for.
    runtime.shutdown_background();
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
        Ok(Ok(Err(message))) => Err(CodeError::Refused(
            match secrets.one_line(&message, MAX_TEXT) {
                m if m.is_empty() => "the plugin gave no reason".to_owned(),
                m => m,
            },
        )),
        Err(_) => Err(CodeError::Failed(too_slow(budget))),
        Ok(Err(_)) if late => Err(CodeError::Failed(too_slow(budget))),
        Ok(Err(e)) => Err(CodeError::Failed(crash_text(
            &e,
            sandbox.limits.refused,
            &stderr,
            secrets,
        ))),
    };
    Call { result, log }
}

fn too_slow(budget: Budget) -> String {
    format!("it took longer than {} seconds", budget.limit.as_secs())
}

/// Why the code crashed: the memory limit, else what it printed (a Rust
/// panic message, say), else Wasmtime's reason.
fn crash_text(
    e: &wasmtime::Error,
    out_of_memory: bool,
    stderr: &Tail,
    secrets: &Secrets,
) -> String {
    if out_of_memory {
        return format!(
            "it needed more than {} MiB of memory",
            MAX_MEMORY / (1024 * 1024)
        );
    }
    let printed = secrets.one_line(&stderr.text(secrets), MAX_TEXT);
    if printed.is_empty() {
        secrets.one_line(&format!("{e:#}"), MAX_TEXT)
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
    fn only_own_ports_can_be_reached() {
        let at = |a: &str| a.parse::<SocketAddr>().expect("address");
        let connect = |a: &str| may_use(&[2121], at(a), SocketAddrUse::TcpConnect);
        assert!(connect("127.0.0.1:2121"));
        for other in [
            "127.0.0.1:80",
            "127.0.0.2:2121",
            "[::1]:2121",
            "10.0.0.1:2121",
        ] {
            assert!(!connect(other), "{other}");
        }
        assert!(may_use(&[2121], at("0.0.0.0:0"), SocketAddrUse::TcpBind));
        assert!(!may_use(
            &[2121],
            at("127.0.0.1:2121"),
            SocketAddrUse::TcpBind
        ));
        assert!(!may_use(
            &[2121],
            at("127.0.0.1:2121"),
            SocketAddrUse::TcpListen
        ));
        assert!(!may_use(
            &[2121],
            at("127.0.0.1:2121"),
            SocketAddrUse::UdpSend
        ));
    }
}
