//! Which program listens on a port, so that "port 80 is in use" can say by
//! whom. Looked up only when a port turns out to be taken.

/// The program that listens on `port` of 127.0.0.1, for a message: `httpd.exe (process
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
    // 127.0.0.1, then all addresses, then all of both kinds.
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    let any6 = "0".repeat(32);
    let inode = [
        ("/proc/net/tcp", format!("{loopback:08X}")),
        ("/proc/net/tcp", "0".repeat(8)),
        ("/proc/net/tcp6", any6),
    ]
    .iter()
    .find_map(|(file, ip)| {
        let text = std::fs::read_to_string(file).ok()?;
        listening_inode(&text, &format!("{ip}:{port:04X}"))
    })?;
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

/// The socket that listens on `addr` in `/proc/net/tcp` or `tcp6`.
#[cfg(target_os = "linux")]
fn listening_inode(text: &str, addr: &str) -> Option<String> {
    text.lines().skip(1).find_map(|l| {
        // sl local remote st queues timer retransmits uid timeout inode
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 9 && f[1] == addr && f[3] == "0A").then(|| f[9].to_owned())
    })
}

#[cfg(target_os = "linux")]
fn name_of(pid: u32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_owned())
}

#[cfg(windows)]
fn pid_on(port: u16) -> Option<u32> {
    // 127.0.0.1, then all addresses, then all of both kinds.
    let v4 = windows::table(false).unwrap_or_default();
    find_row(&v4, &V4, &[u32::from_ne_bytes([127, 0, 0, 1])], port)
        .or_else(|| find_row(&v4, &V4, &[0], port))
        .or_else(|| find_row(&windows::table(true)?, &V6, &[0; 4], port))
}

/// Where a table of listeners has what: words per row, and the places of
/// the local address, the local port and the process.
#[cfg_attr(not(windows), allow(dead_code))]
struct Layout {
    row: usize,
    ip: usize,
    port: usize,
    pid: usize,
}

/// `MIB_TCPROW_OWNER_PID`.
#[cfg_attr(not(windows), allow(dead_code))]
const V4: Layout = Layout {
    row: 6,
    ip: 1,
    port: 2,
    pid: 5,
};

/// `MIB_TCP6ROW_OWNER_PID`.
#[cfg_attr(not(windows), allow(dead_code))]
const V6: Layout = Layout {
    row: 14,
    ip: 0,
    port: 5,
    pid: 13,
};

/// Find the process that listens on `ip` and `port` in a table: a row count,
/// then rows of 32-bit words. Ports are in network order in the first two
/// bytes.
#[cfg_attr(not(windows), allow(dead_code))]
fn find_row(words: &[u32], at: &Layout, ip: &[u32], port: u16) -> Option<u32> {
    let (&count, rows) = words.split_first()?;
    rows.chunks_exact(at.row)
        .take(count as usize)
        .find(|r| {
            let p = r[at.port].to_ne_bytes();
            r[at.ip..].starts_with(ip) && u16::from_be_bytes([p[0], p[1]]) == port
        })
        .map(|r| r[at.pid])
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
        let v4 = [
            [2, 9, port(80), 0, 0, 4],
            [2, 0, port(80), 0, 0, 77],
            [2, 0, port(3307), 0, 0, 5],
        ];
        let table: Vec<u32> = [3].into_iter().chain(v4.concat()).chain([0; 3]).collect();
        assert_eq!(find_row(&table, &V4, &[0], 80), Some(77));
        assert_eq!(find_row(&table, &V4, &[9], 80), Some(4));
        assert_eq!(find_row(&table, &V4, &[0], 443), None);
        assert_eq!(find_row(&[], &V4, &[0], 443), None);
        let v6 = [1, 0, 0, 0, 0, 0, port(80), 0, 0, 0, 0, 0, 0, 2, 12];
        assert_eq!(find_row(&v6, &V6, &[0; 4], 80), Some(12));
    }

    #[test]
    fn names_the_program_on_a_port() {
        for addr in ["127.0.0.1:0", "0.0.0.0:0", "[::]:0"] {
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
