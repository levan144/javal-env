//! Which program listens on a port, so that "port 80 is in use" can say by
//! whom. Looked up only when a port turns out to be taken.

/// The program that listens on `port`, for a message: `httpd.exe (process
/// 1234)`, or `another program` when the system does not tell.
pub fn on(port: u16) -> String {
    let Some(pid) = pid_on(port) else {
        return "another program".into();
    };
    // Windows answers web requests in its own kernel for IIS and others.
    if cfg!(windows) && pid == 4 {
        return "Windows itself (often IIS or another web service)".into();
    }
    match name_of(pid) {
        Some(name) => format!("{name} (process {pid})"),
        None => format!("process {pid}"),
    }
}

#[cfg(target_os = "linux")]
fn pid_on(port: u16) -> Option<u32> {
    let inode = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .find_map(|text| listening_inode(&text, port))?;
    let link = format!("socket:[{inode}]");
    // Programs of other users cannot be looked into; they are left out.
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                fds.flatten()
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == &*link))
            })
        })
}

/// The socket that listens on `port` in `/proc/net/tcp` or `tcp6`.
#[cfg(target_os = "linux")]
fn listening_inode(text: &str, port: u16) -> Option<String> {
    let end = format!(":{port:04X}");
    text.lines().skip(1).find_map(|l| {
        // sl local remote st queues timer retransmits uid timeout inode
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 9 && f[1].ends_with(&end) && f[3] == "0A").then(|| f[9].to_owned())
    })
}

#[cfg(target_os = "linux")]
fn name_of(pid: u32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_owned())
}

#[cfg(windows)]
fn pid_on(port: u16) -> Option<u32> {
    // Words per row, and which of them hold the local port and the process.
    const V4: (usize, usize, usize) = (6, 2, 5);
    const V6: (usize, usize, usize) = (14, 5, 13);
    windows::table(false)
        .and_then(|t| find_row(&t, V4, port))
        .or_else(|| windows::table(true).and_then(|t| find_row(&t, V6, port)))
}

/// Find the process of `port` in a table of listeners: a row count, then
/// rows of 32-bit words. Ports are in network order in the first two bytes.
#[cfg_attr(not(windows), allow(dead_code))]
fn find_row(words: &[u32], (size, at, pid): (usize, usize, usize), port: u16) -> Option<u32> {
    let (&count, rows) = words.split_first()?;
    rows.chunks_exact(size)
        .take(count as usize)
        .find(|r| {
            let p = r[at].to_ne_bytes();
            u16::from_be_bytes([p[0], p[1]]) == port
        })
        .map(|r| r[pid])
}

#[cfg(windows)]
fn name_of(pid: u32) -> Option<String> {
    let path = crate::process::image_path(pid)?;
    Some(path.file_name()?.to_string_lossy().into_owned())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn pid_on(_port: u16) -> Option<u32> {
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn name_of(_pid: u32) -> Option<String> {
    None
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    /// The listening sockets with their processes, as raw words.
    pub fn table(v6: bool) -> Option<Vec<u32>> {
        let family = u32::from(if v6 { AF_INET6 } else { AF_INET });
        let mut bytes: u32 = 16 * 1024;
        // The table can grow between two calls; a few tries are plenty.
        for _ in 0..8 {
            let mut buf = vec![0u32; (bytes as usize).div_ceil(4)];
            bytes = u32::try_from(buf.len() * 4).ok()?;
            // SAFETY: `buf` is a writable, 4-byte aligned buffer of `bytes`
            // bytes, which is what the size argument says; the call writes
            // at most that much and stores the needed size in `bytes`.
            let r = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &raw mut bytes,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            match r {
                NO_ERROR => return Some(buf),
                ERROR_INSUFFICIENT_BUFFER => bytes = bytes.saturating_add(4096),
                _ => return None,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rows() {
        let port = |p: u16| u32::from(p.swap_bytes());
        let v4 = [2, 2, 0, port(80), 0, 0, 4, 2, 0, port(3307), 0, 0, 77, 0, 0];
        assert_eq!(find_row(&v4, (6, 2, 5), 3307), Some(77));
        assert_eq!(find_row(&v4, (6, 2, 5), 443), None);
        assert_eq!(find_row(&[], (6, 2, 5), 443), None);
    }

    #[test]
    fn names_the_program_on_a_port() {
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(l) = std::net::TcpListener::bind(addr) else {
                continue; // no IPv6 here
            };
            let port = l.local_addr().expect("addr").port();
            let by = on(port);
            if cfg!(any(windows, target_os = "linux")) {
                let me = format!("(process {})", std::process::id());
                assert!(by.ends_with(&me) && by.len() > me.len() + 1, "{by}");
            }
            drop(l);
            assert_eq!(on(port), "another program");
        }
    }
}
