//! Other mouse-sharing programs, recognised by process name only (pure; the callers list the
//! processes). Nothing here opens, signals or kills a process.
//!
//! * Windows: client or active-peer programs pause the KVM; *server* programs do not (a server
//!   with no client is inert, and the Linux side withdraws when its client runs) but are
//!   reported as a warning.
//! * Linux: only client programs matter (they grab the local input); `comm` names the program
//!   and, for the programs that ship server and client in one binary, `cmdline` tells which.

/// Windows executables (lower case) that pause the KVM.
pub const WINDOWS_CLIENTS: &[&str] = &[
    "barrierc.exe",
    "synergyc.exe",
    "input-leapc.exe",
    "deskflow-client.exe",
    "mousewithoutborders.exe",
    "sharemouse.exe",
    "lan-mouse.exe",
];

/// Windows KVM server executables (lower case, friendly name): a warning, never a pause.
pub const WINDOWS_SERVERS: &[(&str, &str)] = &[
    ("barriers.exe", "Barrier"),
    ("synergys.exe", "Synergy"),
    ("input-leaps.exe", "Input Leap"),
    ("deskflow-server.exe", "Deskflow"),
    ("deskflow-core.exe", "Deskflow"),
];

/// Linux `comm` names (lower case) that are always a client or active peer.
pub const LINUX_CLIENT_COMMS: &[&str] = &[
    "deskflow-client",
    "barrierc",
    "synergyc",
    "input-leapc",
    "lan-mouse",
    "waynergy",
];

/// Linux programs that are a client only when `cmdline` says so (`deskflow-core client`,
/// `synergy-core --client`).
pub const LINUX_CLIENT_WITH_ARG: &[&str] = &["deskflow-core", "deskflow", "synergy-core"];

/// A Windows process (file name such as `Barrierc.exe`) that pauses the KVM, as its lower-case
/// name.
pub fn windows_client(exe: &str) -> Option<&'static str> {
    let l = exe.trim().to_ascii_lowercase();
    WINDOWS_CLIENTS.iter().copied().find(|n| *n == l)
}

/// A Windows KVM server process: its friendly name for the warning.
pub fn windows_server(exe: &str) -> Option<&'static str> {
    let l = exe.trim().to_ascii_lowercase();
    WINDOWS_SERVERS
        .iter()
        .find(|(n, _)| *n == l)
        .map(|(_, f)| *f)
}

/// A Linux process that is another KVM's client: `comm` is `/proc/PID/comm`, `cmdline` the raw
/// `/proc/PID/cmdline` (NUL-separated; only read for the dual-role programs). Returns the
/// program's name as listed.
pub fn linux_client(comm: &str, cmdline: &str) -> Option<&'static str> {
    let c = comm.trim().to_ascii_lowercase();
    if let Some(n) = LINUX_CLIENT_COMMS.iter().copied().find(|n| *n == c) {
        return Some(n);
    }
    let n = LINUX_CLIENT_WITH_ARG.iter().copied().find(|n| *n == c)?;
    // argv[0] is the program itself; a client is asked for with `client` or `--client`.
    cmdline
        .split('\0')
        .skip(1)
        .any(|a| {
            let a = a.trim().to_ascii_lowercase();
            a == "client" || a == "--client"
        })
        .then_some(n)
}

/// Does this `comm` need its `cmdline` read?
pub fn linux_needs_cmdline(comm: &str) -> bool {
    let c = comm.trim().to_ascii_lowercase();
    LINUX_CLIENT_WITH_ARG.contains(&c.as_str())
}

/// Does this Linux KVM client maintain a TCP connection to its server while active?
///
/// Synergy-family clients (`barrierc`, `synergyc`, `synergy-core`, `input-leapc`, `deskflow*`,
/// `waynergy`) hold an established TCP socket to the server whenever they are connected; when
/// their server is off or unreachable they sit in a reconnect loop without grabbing input.
/// `lan-mouse` uses UDP/DTLS, so process presence alone counts as active for it.
pub fn linux_client_uses_tcp(name: &str) -> bool {
    !name.trim().eq_ignore_ascii_case("lan-mouse")
}

/// Parse a `readlink("/proc/<pid>/fd/<n>")` target such as `"socket:[169210]"` into its inode.
pub fn parse_socket_link(target: &str) -> Option<u64> {
    let rest = target.trim().strip_prefix("socket:[")?;
    let digits = rest.strip_suffix(']')?;
    let ino: u64 = digits.parse().ok()?;
    (ino > 0).then_some(ino)
}

fn parse_proc_v4(hex_addr_port: &str) -> Option<std::net::Ipv4Addr> {
    let (hex_ip, _port) = hex_addr_port.split_once(':')?;
    if hex_ip.len() != 8 {
        return None;
    }
    let raw = u32::from_str_radix(hex_ip, 16).ok()?;
    Some(std::net::Ipv4Addr::from(raw.to_ne_bytes()))
}

fn parse_proc_v6(hex_addr_port: &str) -> Option<std::net::Ipv6Addr> {
    let (hex_ip, _port) = hex_addr_port.split_once(':')?;
    if hex_ip.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for i in 0..4 {
        let w = u32::from_str_radix(&hex_ip[i * 8..i * 8 + 8], 16).ok()?;
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    Some(std::net::Ipv6Addr::from(bytes))
}

/// Collect socket inodes from `/proc/net/tcp` and `/proc/net/tcp6` that are in `TCP_ESTABLISHED`
/// (`01`) to a non-loopback, non-unspecified remote address.
///
/// Local IPC sockets (for example between the `deskflow` GUI and `deskflow-core` on `127.0.0.1`
/// or `::1`) and half-open reconnect attempts (`SYN_SENT` = `02`) are excluded.
pub fn established_remote_tcp_inodes(tcp_v4: &str, tcp_v6: &str) -> std::collections::HashSet<u64> {
    let mut out = std::collections::HashSet::new();
    for line in tcp_v4.lines() {
        let mut it = line.split_whitespace();
        let Some(sl) = it.next() else { continue };
        if !sl.ends_with(':') {
            continue;
        }
        let (_local, Some(rem), Some(st)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if !st.eq_ignore_ascii_case("01") {
            continue;
        }
        let Some(ip) = parse_proc_v4(rem) else {
            continue;
        };
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        // Skip tx_queue:rx_queue, tr:tm->when, retrnsmt, uid, timeout -> inode is next (index 9).
        let Some(ino_str) = it.nth(5) else { continue };
        if let Ok(ino) = ino_str.parse::<u64>()
            && ino > 0
        {
            out.insert(ino);
        }
    }
    for line in tcp_v6.lines() {
        let mut it = line.split_whitespace();
        let Some(sl) = it.next() else { continue };
        if !sl.ends_with(':') {
            continue;
        }
        let (_local, Some(rem), Some(st)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if !st.eq_ignore_ascii_case("01") {
            continue;
        }
        let Some(ip) = parse_proc_v6(rem) else {
            continue;
        };
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip
                .to_ipv4_mapped()
                .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        {
            continue;
        }
        let Some(ino_str) = it.nth(5) else { continue };
        if let Ok(ino) = ino_str.parse::<u64>()
            && ino > 0
        {
            out.insert(ino);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_clients_match_exactly_and_case_insensitively() {
        for n in [
            "barrierc.exe",
            "SynergyC.exe",
            "INPUT-LEAPC.EXE",
            "deskflow-client.exe",
            "MouseWithoutBorders.exe",
            "ShareMouse.exe",
            "lan-mouse.exe",
        ] {
            assert!(windows_client(n).is_some(), "{n}");
        }
        for n in [
            "barriers.exe",
            "barrierc",
            "barrierc.exe.bak",
            "xbarrierc.exe",
            "deskflow-core.exe",
            "windowbridge.exe",
            "",
        ] {
            assert!(windows_client(n).is_none(), "{n}");
        }
    }

    #[test]
    fn windows_servers_warn_but_are_not_clients() {
        for (n, f) in [
            ("Barriers.exe", "Barrier"),
            ("synergys.exe", "Synergy"),
            ("input-leaps.exe", "Input Leap"),
            ("deskflow-server.exe", "Deskflow"),
            ("Deskflow-Core.exe", "Deskflow"),
        ] {
            assert_eq!(windows_server(n), Some(f));
            assert!(windows_client(n).is_none());
        }
        assert!(windows_server("barrierc.exe").is_none());
    }

    #[test]
    fn linux_plain_clients() {
        for n in [
            "deskflow-client",
            "barrierc",
            "SYNERGYC",
            "input-leapc",
            "lan-mouse",
            "waynergy",
        ] {
            assert!(linux_client(n, "").is_some(), "{n}");
        }
        for n in [
            "barriers",
            "synergys",
            "input-leaps",
            "deskflow-server",
            "bash",
        ] {
            assert!(linux_client(n, "").is_none(), "{n}");
        }
    }

    #[test]
    fn linux_dual_role_programs_need_the_client_argument() {
        let client = "deskflow-core\0client\0--name\0x\0";
        let server = "deskflow-core\0server\0--config\0c\0";
        assert_eq!(linux_client("deskflow-core", client), Some("deskflow-core"));
        assert_eq!(linux_client("deskflow-core", server), None);
        assert_eq!(
            linux_client("deskflow", "deskflow\0--client\0"),
            Some("deskflow")
        );
        assert_eq!(linux_client("deskflow", "deskflow\0"), None);
        assert_eq!(
            linux_client("synergy-core", "synergy-core\0--client\0h"),
            Some("synergy-core")
        );
        assert_eq!(
            linux_client("synergy-core", "synergy-core\0--server\0"),
            None
        );
        // argv[0] never counts, and an unrelated program with "client" in its args does not.
        assert_eq!(linux_client("deskflow-core", "client\0"), None);
        assert_eq!(linux_client("bash", "bash\0client\0"), None);
        assert!(linux_needs_cmdline("deskflow-core"));
        assert!(!linux_needs_cmdline("barrierc"));
        assert!(linux_client_uses_tcp("deskflow-core"));
        assert!(linux_client_uses_tcp("barrierc"));
        assert!(!linux_client_uses_tcp("lan-mouse"));
    }

    #[test]
    fn proc_tcp_distinguishes_connected_from_retrying_or_loopback() {
        assert_eq!(parse_socket_link("socket:[169210]"), Some(169210));
        assert_eq!(parse_socket_link("socket:[0]"), None);
        assert_eq!(parse_socket_link("pipe:[123]"), None);

        let tcp4 = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F91 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 20347
   1: 0100007F:9C40 0100007F:60E0 01 00000000:00000000 00:00000000 00000000  1000        0 21111
   2: 3032A8C0:D123 0100A8C0:60E0 02 00000001:00000000 01:00000064 00000000  1000        0 33333
   3: 3032A8C0:D124 EE32A8C0:60E0 01 00000000:00000000 00:00000000 00000000  1000        0 44444
   4: 3032A8C0:49C0 EE32A8C0:CB77 06 00000000:00000000 03:00000A16 00000000     0        0 0
";
        // v6: loopback ::1 (ignored), IPv4-mapped loopback ::ffff:127.0.0.1 (ignored), ULA peer fd22::1 (kept).
        let tcp6 = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:9C40 00000000000000000000000001000000:60E0 01 00000000:00000000 00:00000000 00000000  1000        0 55555
   1: 0000000000000000FFFF00000100007F:9C40 0000000000000000FFFF00000100007F:60E0 01 00000000:00000000 00:00000000 00000000  1000        0 66666
   2: 000022FD000000000000000002000000:D200 000022FD000000000000000001000000:60E0 01 00000000:00000000 00:00000000 00000000  1000        0 77777
";
        let inodes = established_remote_tcp_inodes(tcp4, tcp6);
        assert!(inodes.contains(&44444), "established LAN peer");
        assert!(inodes.contains(&77777), "established IPv6 LAN peer");
        assert!(!inodes.contains(&20347), "LISTEN excluded");
        assert!(!inodes.contains(&21111), "loopback IPC excluded");
        assert!(!inodes.contains(&33333), "SYN_SENT reconnect excluded");
        assert!(!inodes.contains(&55555), "IPv6 loopback excluded");
        assert!(
            !inodes.contains(&66666),
            "IPv4-mapped loopback in tcp6 excluded"
        );
    }
}
