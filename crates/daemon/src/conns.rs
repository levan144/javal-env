//! The machine's TCP connection table, to tell whether anyone uses a
//! service that the daemon does not sit in front of (a database). Read once
//! a minute, and only while an on-demand service is awake.

use std::collections::HashSet;
use std::io;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};

/// Whether this platform's table can be read. Without it nobody could tell
/// that a service is idle, so only web servers run on demand there.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// One TCP connection with both ends on IPv4 (IPv4-mapped included).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Conn {
    pub local: SocketAddrV4,
    pub remote: SocketAddrV4,
    /// Established or being set up. Otherwise it is closing or closed: the
    /// system keeps listing those for a while, which shows short
    /// connections that came and went between two looks.
    pub open: bool,
}

impl Conn {
    /// Whether this is a loopback connection to (or from) one of `ports`.
    fn touches(&self, ports: &[u16]) -> bool {
        [self.local, self.remote]
            .iter()
            .any(|a| a.ip().is_loopback() && ports.contains(&a.port()))
    }
}

/// The connections of this machine; listening sockets left out.
#[derive(Debug, Default)]
pub struct Table {
    pub tcp: Vec<Conn>,
    /// Server ends of open Unix socket connections, by the socket's path
    /// (MariaDB on Linux also listens on one).
    pub unix: Vec<PathBuf>,
}

impl Table {
    /// Whether anyone is connected to a Unix socket in `dir`.
    pub fn unix_under(&self, dir: &Path) -> bool {
        self.unix.iter().any(|p| p.starts_with(dir))
    }
}

/// Read the connection table.
pub fn table() -> io::Result<Table> {
    #[cfg(target_os = "linux")]
    let unix = parse_unix(&std::fs::read_to_string("/proc/net/unix").unwrap_or_default());
    #[cfg(not(target_os = "linux"))]
    let unix = Vec::new();
    Ok(Table { tcp: tcp()?, unix })
}

/// Parse `/proc/net/unix`: connected sockets (state 03) that have a path.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_unix(text: &str) -> Vec<PathBuf> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            // Num RefCount Protocol Flags Type St Inode Path
            let state = l.split_whitespace().nth(5)?;
            let path = &l[l.find('/')?..];
            (state == "03").then(|| PathBuf::from(path))
        })
        .collect()
}

fn tcp() -> io::Result<Vec<Conn>> {
    #[cfg(target_os = "linux")]
    {
        let mut out = parse_proc(&std::fs::read_to_string("/proc/net/tcp")?);
        // Java and others use IPv6 sockets for IPv4 connections. The file is
        // missing where IPv6 is off.
        if let Ok(v6) = std::fs::read_to_string("/proc/net/tcp6") {
            out.extend(parse_proc(&v6));
        }
        Ok(out)
    }
    #[cfg(windows)]
    {
        windows::table().map(|words| parse_rows(&words))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// What earlier looks at the table saw of one service's connections.
#[derive(Debug, Default)]
pub struct Seen {
    closed: HashSet<(SocketAddrV4, SocketAddrV4)>,
}

impl Seen {
    /// Whether `ports` were used since the last look: a connection is open,
    /// or one closed that was not listed as closed before.
    pub fn used(&mut self, table: &[Conn], ports: &[u16]) -> bool {
        let mut open = false;
        let mut closed = HashSet::new();
        for c in table.iter().filter(|c| c.touches(ports)) {
            if c.open {
                open = true;
            } else {
                closed.insert((c.local, c.remote));
            }
        }
        let new = closed.iter().any(|c| !self.closed.contains(c));
        self.closed = closed;
        open || new
    }
}

/// Parse `/proc/net/tcp` or `/proc/net/tcp6`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc(text: &str) -> Vec<Conn> {
    // Addresses are printed as 32-bit words in this machine's byte order.
    fn word(hex: &str) -> Option<[u8; 4]> {
        Some(u32::from_str_radix(hex, 16).ok()?.to_ne_bytes())
    }
    fn addr(field: &str) -> Option<SocketAddrV4> {
        let (ip, port) = field.split_once(':')?;
        let ip = match ip.len() {
            8 => word(ip)?,
            32 => {
                let mapped = word(ip.get(..8)?)? == [0; 4]
                    && word(ip.get(8..16)?)? == [0; 4]
                    && word(ip.get(16..24)?)? == [0, 0, 0xff, 0xff];
                if !mapped {
                    return None;
                }
                word(ip.get(24..)?)?
            }
            _ => return None,
        };
        Some(SocketAddrV4::new(
            ip.into(),
            u16::from_str_radix(port, 16).ok()?,
        ))
    }
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            let (local, remote) = (addr(f.next()?)?, addr(f.next()?)?);
            // 01 established, 02 SYN sent, 03 SYN received, 0A listening.
            let open = match f.next()? {
                "0A" => return None,
                state => matches!(state, "01" | "02" | "03"),
            };
            Some(Conn {
                local,
                remote,
                open,
            })
        })
        .collect()
}

/// Parse a `MIB_TCPTABLE`: a row count, then five 32-bit words per row
/// (state, local address and port, remote address and port).
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_rows(words: &[u32]) -> Vec<Conn> {
    let Some((&count, rows)) = words.split_first() else {
        return Vec::new();
    };
    // Addresses are in network order; ports too, in the first two bytes.
    let addr = |ip: u32, port: u32| {
        let p = port.to_ne_bytes();
        SocketAddrV4::new(ip.to_ne_bytes().into(), u16::from_be_bytes([p[0], p[1]]))
    };
    rows.as_chunks::<5>()
        .0
        .iter()
        .take(count as usize)
        // 2 listening, 3 SYN sent, 4 SYN received, 5 established.
        .filter(|r| r[0] != 2)
        .map(|r| Conn {
            local: addr(r[1], r[2]),
            remote: addr(r[3], r[4]),
            open: matches!(r[0], 3..=5),
        })
        .collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::io;

    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::GetTcpTable;

    /// The IPv4 table as raw words; it also lists IPv4 connections of
    /// dual-stack sockets.
    pub fn table() -> io::Result<Vec<u32>> {
        let mut bytes: u32 = 16 * 1024;
        // The table can grow between two calls; a few tries are plenty.
        for _ in 0..8 {
            let mut buf = vec![0u32; (bytes as usize).div_ceil(4)];
            bytes = u32::try_from(buf.len() * 4).map_err(io::Error::other)?;
            // SAFETY: `buf` is a writable, 4-byte aligned buffer of `bytes`
            // bytes, which is what the size argument says; the call writes
            // at most that much and stores the needed size in `bytes`.
            let r = unsafe { GetTcpTable(buf.as_mut_ptr().cast(), &raw mut bytes, 0) };
            match r {
                NO_ERROR => return Ok(buf),
                // Room for rows that appear before the next call.
                ERROR_INSUFFICIENT_BUFFER => bytes = bytes.saturating_add(4096),
                e => return Err(io::Error::from_raw_os_error(e.cast_signed())),
            }
        }
        Err(io::Error::other("the TCP table keeps growing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(local: &str, remote: &str, open: bool) -> Conn {
        Conn {
            local: local.parse().expect("local"),
            remote: remote.parse().expect("remote"),
            open,
        }
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn parses_proc_tables() {
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue\n\
             0: 0100007F:0CEB 00000000:0000 0A 00000000:00000000 00:00000000\n\
             1: 0100007F:0CEB 0100007F:C350 01 00000000:00000000 00:00000000\n\
             2: 0100007F:C351 0100007F:0CEB 06 00000000:00000000 03:00000000\n\
             junk\n";
        assert_eq!(
            parse_proc(v4),
            vec![
                conn("127.0.0.1:3307", "127.0.0.1:50000", true),
                conn("127.0.0.1:50001", "127.0.0.1:3307", false),
            ]
        );
        let v6 = "header\n\
             0: 0000000000000000FFFF00000100007F:23F0 0000000000000000FFFF00000100007F:C350 01 0\n\
             1: 00000000000000000000000001000000:23F0 00000000000000000000000001000000:C350 01 0\n";
        assert_eq!(
            parse_proc(v6),
            vec![conn("127.0.0.1:9200", "127.0.0.1:50000", true)]
        );
    }

    #[test]
    fn parses_unix_sockets() {
        let text = "Num       RefCount Protocol Flags    Type St Inode Path\n\
             0000: 00000002 00000000 00010000 0001 01 100 /data/my db/mysqld.sock\n\
             0000: 00000003 00000000 00000000 0001 03 101 /data/my db/mysqld.sock\n\
             0000: 00000003 00000000 00000000 0001 03 102\n\
             0000: 00000003 00000000 00000000 0001 03 103 @abstract\n";
        let t = Table {
            tcp: vec![],
            unix: parse_unix(text),
        };
        assert_eq!(t.unix, vec![PathBuf::from("/data/my db/mysqld.sock")]);
        assert!(t.unix_under(Path::new("/data/my db")));
        assert!(!t.unix_under(Path::new("/data/my")));
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn parses_windows_rows() {
        let lo = 0x0100_007F;
        let port = |p: u16| u32::from(p.swap_bytes());
        let words = [
            3,
            2,
            lo,
            port(3307),
            0,
            0, // listening
            5,
            lo,
            port(3307),
            lo,
            port(50000),
            11,
            lo,
            port(50001),
            lo,
            port(3307),
            // Past the row count: left over buffer.
            5,
            lo,
            port(1),
            lo,
            port(2),
        ];
        assert_eq!(
            parse_rows(&words),
            vec![
                conn("127.0.0.1:3307", "127.0.0.1:50000", true),
                conn("127.0.0.1:50001", "127.0.0.1:3307", false),
            ]
        );
        assert!(parse_rows(&[]).is_empty());
    }

    #[test]
    fn use_is_an_open_or_newly_closed_connection() {
        let ports = [3307];
        let open = conn("127.0.0.1:3307", "127.0.0.1:50000", true);
        let closed = conn("127.0.0.1:50001", "127.0.0.1:3307", false);
        let mut seen = Seen::default();
        assert!(!seen.used(&[], &ports));
        assert!(seen.used(&[open], &ports));
        assert!(seen.used(&[open], &ports), "still open");
        assert!(seen.used(&[closed], &ports), "came and went");
        assert!(!seen.used(&[closed], &ports), "the same one, still listed");
        // Another machine's database, and other ports, are not ours.
        let remote = conn("192.168.1.5:50002", "192.168.1.9:3307", true);
        let other = conn("127.0.0.1:3306", "127.0.0.1:50003", true);
        assert!(!seen.used(&[remote, other], &ports));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_real_table_lists_a_unix_socket_connection() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("db.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        assert!(!table().expect("table").unix_under(dir.path()), "listening");
        let _client = std::os::unix::net::UnixStream::connect(&path).expect("connect");
        let _server = l.accept().expect("accept");
        assert!(table().expect("table").unix_under(dir.path()));
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn the_real_table_lists_a_connection() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        let mut seen = Seen::default();
        assert!(
            !seen.used(&tcp().expect("table"), &[port]),
            "listening only"
        );
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (server, _) = l.accept().expect("accept");
        assert!(seen.used(&tcp().expect("table"), &[port]));
        drop((client, server));
        assert!(
            seen.used(&tcp().expect("table"), &[port]),
            "a closed connection is still listed"
        );
    }
}
