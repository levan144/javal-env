//! Standard error of plugin code: only its last part is kept, to say why
//! the code crashed.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use javal_env_core::plugin::Secrets;
use tokio::io::AsyncWrite;
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p2::{OutputStream, Pollable, StreamResult};

const KEEP: usize = 4096;
/// Longest a secret setting can be, in bytes.
const MAX_SECRET: usize = 256;

/// Accepts everything and remembers the end.
#[derive(Debug, Clone, Default)]
pub struct Tail(Arc<Mutex<Vec<u8>>>);

impl Tail {
    fn push(&self, bytes: &[u8]) {
        let mut buf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        buf.extend_from_slice(bytes);
        if buf.len() > KEEP {
            let cut = buf.len() - KEEP;
            buf.drain(..cut);
        }
    }

    /// What was written last, without part of a secret at its start.
    pub fn text(&self, secrets: &Secrets) -> String {
        let buf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&buf);
        if buf.len() < KEEP {
            return text.into_owned();
        }
        // The cut may have left the end of a secret at the start, where it is
        // not recognised. Blank the whole ones, then drop that much.
        let blanked = secrets.one_line(&text, KEEP);
        blanked.chars().skip(MAX_SECRET).collect()
    }
}

impl IsTerminal for Tail {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for Tail {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }

    fn p2_stream(&self) -> Box<dyn OutputStream> {
        Box::new(self.clone())
    }
}

impl OutputStream for Tail {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.push(&bytes);
        Ok(())
    }

    fn flush(&mut self) -> StreamResult<()> {
        Ok(())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        Ok(64 * 1024)
    }
}

#[wasmtime_wasi::async_trait]
impl Pollable for Tail {
    async fn ready(&mut self) {}
}

impl AsyncWrite for Tail {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.push(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_end() {
        let t = Tail::default();
        let secrets = Secrets::new(vec!["hunter22".to_owned()]);
        t.push(b"hunter22");
        assert_eq!(t.text(&secrets), "hunter22");
        // Leaves `ter22` as the first of the kept bytes.
        t.push(&vec![b'a'; KEEP - 12]);
        t.push(b"the end");
        let text = t.text(&secrets);
        assert!(!text.contains("22"), "{text}");
        assert!(text.ends_with("athe end"));
    }
}
