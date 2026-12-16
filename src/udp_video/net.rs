//! Sockets and addresses of the UDP video lane (M19 second half).
//!
//! - LAN gate and address normalization for the offer (review fix: `try_into_v4`, no
//!   link-local IPv6 in phase 1, no unspecified address).
//! - Socket setup: bound to one interface address, never the wildcard, with
//!   `SIO_UDP_CONNRESET` off on Windows (otherwise one ICMP port-unreachable makes the next
//!   `recv` fail with WSAECONNRESET) and larger kernel buffers.
//! - The lane clock: microseconds since the lane started, mod 2^32 (the `send_us` field).

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

/// Receive buffer the viewer asks for (Moonlight uses a similar size): an IDR at 4K arrives
/// as hundreds of datagrams in one burst.
pub const VIEWER_RCVBUF: usize = 4 * 1024 * 1024;
/// Send buffer the host asks for, so a burst never waits in `send`.
pub const HOST_SNDBUF: usize = 2 * 1024 * 1024;

fn is_lan_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// RFC 1918, link-local and unique-local addresses (v4-mapped too). CGNAT is not LAN. Same rule
/// as `platform::windows_qos::is_lan`, here for every platform.
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_lan_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_lan_v4(v4),
            None => {
                let s0 = v6.segments()[0];
                (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
            }
        },
    }
}

fn is_link_local_v6(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80)
}

/// The address a lane endpoint may use, normalized, or why not: v4-mapped IPv6 becomes IPv4,
/// an unspecified address is refused (KCP streams report one), link-local IPv6 is refused in
/// phase 1 (its scope id does not travel in the offer), and the address must be on the LAN.
pub fn lane_ip(ip: IpAddr) -> Result<IpAddr, &'static str> {
    let ip = hbb_common::try_into_v4(SocketAddr::new(ip, 0)).ip();
    if ip.is_unspecified() {
        return Err("unspecified address");
    }
    if ip.is_loopback() {
        return Err("loopback address");
    }
    if is_link_local_v6(ip) {
        return Err("link-local IPv6");
    }
    if !is_lan(ip) {
        return Err("not a LAN address");
    }
    Ok(ip)
}

/// The viewer's address for an internet lane (M24), normalized, or why not: a unicast address
/// that is not on the LAN (that path has its own gate), not loopback, unspecified, link-local
/// or multicast. CGNAT and other shared ranges count as internet (a tunnel or a carrier NAT:
/// the WAN datagram size is the safe one there).
pub fn wan_ip(ip: IpAddr) -> Result<IpAddr, &'static str> {
    let ip = hbb_common::try_into_v4(SocketAddr::new(ip, 0)).ip();
    if ip.is_unspecified() {
        return Err("unspecified address");
    }
    if ip.is_loopback() {
        return Err("loopback address");
    }
    if ip.is_multicast() || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()) {
        return Err("multicast address");
    }
    if is_link_local_v6(ip) {
        return Err("link-local IPv6");
    }
    if is_lan(ip) {
        return Err("a LAN address");
    }
    Ok(ip)
}

/// The wildcard address of `ip`'s family: an internet lane socket is bound to it (the session's
/// own local address can be a KCP stream's unspecified one, and the route to the viewer is the
/// system's choice).
pub fn any_of_family(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
    }
}

/// 100.64.0.0/10 (RFC 6598): carrier-grade NAT and overlay networks (Tailscale).
pub fn is_shared_v4(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
}

/// How long a lane end waits for the rendezvous server's DNS lookup.
pub const DNS_FOR: Duration = Duration::from_millis(1000);

/// The rendezvous server's UDP address in `peer`'s family, for the NAT mapping query; `peer` is
/// the other end's session address. Blocking DNS, called on a lane thread and bounded by
/// `DNS_FOR` (the lookup runs on a helper thread; a late answer is dropped). None for an empty
/// server, IPv6 (no NAT to learn there: the lane socket's local port is its public port), a peer
/// in 100.64.0.0/10 (an overlay or in-carrier path: the port the rendezvous server sees is that
/// of another path, the local port is the one this path reaches), or no answer in time.
pub fn rendezvous_udp(server: &str, peer: IpAddr) -> Option<SocketAddr> {
    use std::net::ToSocketAddrs;
    if server.is_empty() || peer.is_ipv6() || is_shared_v4(peer) {
        return None;
    }
    let host = hbb_common::socket_client::check_port(server, hbb_common::config::RENDEZVOUS_PORT);
    let v4 = peer.is_ipv4();
    if let Ok(a) = host.parse::<SocketAddr>() {
        return (a.is_ipv4() == v4).then_some(a);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("udp-video-dns".to_owned())
        .spawn(move || {
            let found = host
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.find(|a| a.is_ipv4() == v4));
            let _ = tx.send(found);
        })
        .ok()?;
    rx.recv_timeout(DNS_FOR).ok().flatten()
}

/// The IPv4 address of a forwarded lane's public host (`udp-video-public-host`: an IPv4 address
/// or a DNS name), or None. Blocking DNS, called on a lane thread and bounded by `DNS_FOR` like
/// [`rendezvous_udp`]. IPv4 only: the forwarded lane binds the IPv4 wildcard (a router port
/// forward is an IPv4 NAT rule).
pub fn resolve_v4(host: &str) -> Option<IpAddr> {
    use std::net::ToSocketAddrs;
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        let ip = hbb_common::try_into_v4(SocketAddr::new(ip, 0)).ip();
        return ip.is_ipv4().then_some(ip);
    }
    let name = host.to_owned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("udp-video-dns".to_owned())
        .spawn(move || {
            let found = (name.as_str(), 0u16)
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.find(|a| a.is_ipv4()))
                .map(|a| a.ip());
            let _ = tx.send(found);
        })
        .ok()?;
    rx.recv_timeout(DNS_FOR).ok().flatten()
}

/// How long a lane end asks the rendezvous server for its public port.
pub const NAT_QUERY_FOR: Duration = Duration::from_millis(1000);
const NAT_QUERY_EVERY: Duration = Duration::from_millis(150);

/// The public UDP port of `socket` (unconnected) as the rendezvous server sees it: the reply to
/// a `TestNatRequest`, the query the session's own UDP punch uses. Asked every 150 ms for up to
/// `wait`; only a reply from `server` counts. None when the server does not answer.
pub fn nat_port(socket: &UdpSocket, server: SocketAddr, wait: Duration) -> Option<u16> {
    use hbb_common::{
        protobuf::Message as _,
        rendezvous_proto::{rendezvous_message, RendezvousMessage, TestNatRequest},
    };
    let mut req = RendezvousMessage::new();
    req.set_test_nat_request(TestNatRequest::default());
    let req = req.write_to_bytes().ok()?;
    let started = Instant::now();
    let mut next = started;
    let mut buf = [0u8; 1500];
    let mut timeout = ReadTimeout::new();
    loop {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= wait {
            return None;
        }
        if now >= next {
            let _ = socket.send_to(&req, server);
            next = now + NAT_QUERY_EVERY;
        }
        let left = next
            .saturating_duration_since(now)
            .min(wait - elapsed)
            .max(Duration::from_millis(1));
        timeout.set(socket, left);
        let Ok((n, src)) = socket.recv_from(&mut buf) else {
            continue;
        };
        if hbb_common::try_into_v4(src) != hbb_common::try_into_v4(server) {
            continue;
        }
        if let Ok(RendezvousMessage {
            union: Some(rendezvous_message::Union::TestNatResponse(r)),
            ..
        }) = RendezvousMessage::parse_from_bytes(&buf[..n])
        {
            if let Some(port) = u16::try_from(r.port).ok().filter(|p| *p != 0) {
                return Some(port);
            }
        }
    }
}

/// Drops whatever waits in the socket's receive queue (extra NAT replies): `connect` does not
/// flush it.
pub fn drain(socket: &UdpSocket) {
    if socket.set_nonblocking(true).is_ok() {
        let mut buf = [0u8; 1500];
        while socket.recv_from(&mut buf).is_ok() {}
        let _ = socket.set_nonblocking(false);
    }
}

/// The IP of an offer's `ip` bytes (4 or 16).
pub fn ip_from_bytes(b: &[u8]) -> Option<IpAddr> {
    match b.len() {
        4 => Some(IpAddr::from(<[u8; 4]>::try_from(b).ok()?)),
        16 => Some(IpAddr::from(<[u8; 16]>::try_from(b).ok()?)),
        _ => None,
    }
}

pub fn ip_to_bytes(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

/// A blocking UDP socket bound to `(ip, 0)` with the lane's socket options. Option failures
/// are logged by the caller from the returned notes; only the bind itself can fail.
pub fn bind(ip: IpAddr, rcvbuf: usize, sndbuf: usize) -> io::Result<(UdpSocket, Vec<String>)> {
    bind_port(ip, 0, rcvbuf, sndbuf)
}

/// [`bind`] at a given port: a forwarded lane's fixed `udp-video-port`.
pub fn bind_port(
    ip: IpAddr,
    port: u16,
    rcvbuf: usize,
    sndbuf: usize,
) -> io::Result<(UdpSocket, Vec<String>)> {
    let socket = UdpSocket::bind(SocketAddr::new(ip, port))?;
    let mut notes = Vec::new();
    #[cfg(windows)]
    {
        if let Err(e) = win::connreset_off(&socket) {
            notes.push(format!("SIO_UDP_CONNRESET: {e}"));
        }
        if rcvbuf > 0 {
            if let Err(e) = win::set_buf(&socket, win::SO_RCVBUF, rcvbuf) {
                notes.push(format!("SO_RCVBUF: {e}"));
            }
        }
        if sndbuf > 0 {
            if let Err(e) = win::set_buf(&socket, win::SO_SNDBUF, sndbuf) {
                notes.push(format!("SO_SNDBUF: {e}"));
            }
        }
    }
    // Android viewers (Quest): the default receive buffer (about 200 KB) is smaller than one
    // key frame burst, so ask for the same sizes as on Windows (capped by net.core.rmem_max).
    #[cfg(target_os = "android")]
    {
        if rcvbuf > 0 {
            if let Err(e) = unix::set_buf(&socket, hbb_common::libc::SO_RCVBUF, rcvbuf) {
                notes.push(format!("SO_RCVBUF: {e}"));
            }
        }
        if sndbuf > 0 {
            if let Err(e) = unix::set_buf(&socket, hbb_common::libc::SO_SNDBUF, sndbuf) {
                notes.push(format!("SO_SNDBUF: {e}"));
            }
        }
    }
    #[cfg(not(any(windows, target_os = "android")))]
    let _ = (rcvbuf, sndbuf);
    Ok((socket, notes))
}

/// Read timeouts the receive loops switch between: short while a frame is being reassembled
/// (its loss deadline is near), long when idle.
pub const RECV_TIMEOUT_BUSY: Duration = Duration::from_millis(5);
pub const RECV_TIMEOUT_IDLE: Duration = Duration::from_millis(100);

/// Sets the read timeout only when it changes (one syscall saved per datagram).
pub struct ReadTimeout(Option<Duration>);

impl ReadTimeout {
    pub fn new() -> Self {
        Self(None)
    }

    pub fn set(&mut self, socket: &UdpSocket, t: Duration) {
        if self.0 != Some(t) && socket.set_read_timeout(Some(t)).is_ok() {
            self.0 = Some(t);
        }
    }
}

/// Whether a `recv` error is only the read timeout.
pub fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Microseconds since the lane started, mod 2^32. Only differences are used.
#[derive(Clone, Copy)]
pub struct LaneClock(Instant);

impl LaneClock {
    pub fn new() -> Self {
        Self(Instant::now())
    }

    pub fn us(&self, at: Instant) -> u32 {
        at.saturating_duration_since(self.0).as_micros() as u32
    }

    pub fn now_us(&self) -> u32 {
        self.us(Instant::now())
    }

    /// Time since the lane started.
    pub fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
}

/// `a - b` for two lane-clock values, as a signed number (valid within +-35 minutes).
pub fn us_diff(a: u32, b: u32) -> i64 {
    a.wrapping_sub(b) as i32 as i64
}

// ---------------------------------------------------------------------------------------------
// b30 (spec 1.4): received-TOS histogram (option `udp-video-log-tos`, off by default). Only
// `platform::windows_net_priority::LaneNetPriority` uses these; with the option off nothing here
// runs and the receive loops call `recv_from` as before.

/// Asks the socket to report each datagram's TOS / traffic class (`IP_RECVTOS` or
/// `IPV6_RECVTCLASS`). Windows only; elsewhere `Unsupported`.
pub fn enable_recv_tos(socket: &UdpSocket) -> io::Result<()> {
    #[cfg(windows)]
    {
        win::enable_recv_tos(socket)
    }
    #[cfg(not(windows))]
    {
        let _ = socket;
        Err(io::Error::new(io::ErrorKind::Unsupported, "IP_RECVTOS"))
    }
}

/// `recv_from` that also returns the datagram's TOS byte when the socket reports it (after
/// [`enable_recv_tos`]). The socket's read timeout applies as for `recv_from`.
pub fn recv_from_tos(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(usize, SocketAddr, Option<u8>)> {
    #[cfg(windows)]
    {
        win::recv_from_tos(socket, buf)
    }
    #[cfg(not(windows))]
    {
        socket.recv_from(buf).map(|(n, a)| (n, a, None))
    }
}

/// Received TOS bytes counted per value, plus datagrams that carried none.
#[derive(Clone)]
pub struct TosHistogram {
    counts: [u32; 256],
    none: u32,
}

impl TosHistogram {
    pub fn new() -> Self {
        Self {
            counts: [0; 256],
            none: 0,
        }
    }

    pub fn record(&mut self, tos: Option<u8>) {
        match tos {
            Some(t) => self.counts[t as usize] = self.counts[t as usize].saturating_add(1),
            None => self.none = self.none.saturating_add(1),
        }
    }

    pub fn total(&self) -> u64 {
        self.counts.iter().map(|c| *c as u64).sum::<u64>() + self.none as u64
    }

    /// `n=<all> none=<no TOS> dscp=<v>:<count>,... ecn=<v>:<count>,...` (ECN only when set).
    pub fn summary(&self) -> String {
        let mut dscp = [0u64; 64];
        let mut ecn = [0u64; 4];
        for (tos, c) in self.counts.iter().enumerate() {
            dscp[tos >> 2] += *c as u64;
            ecn[tos & 3] += *c as u64;
        }
        let list = |v: &[u64], skip_zero_key: bool| -> String {
            v.iter()
                .enumerate()
                .filter(|(k, c)| **c > 0 && !(skip_zero_key && *k == 0))
                .map(|(k, c)| format!("{k}:{c}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let dscp = list(&dscp, false);
        let ecn = list(&ecn, true);
        format!(
            "n={} none={} dscp={}{}",
            self.total(),
            self.none,
            if dscp.is_empty() { "-" } else { &dscp },
            if ecn.is_empty() {
                String::new()
            } else {
                format!(" ecn={ecn}")
            }
        )
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

/// The TOS / traffic class carried in a `WSARecvMsg` control buffer (Windows `WSACMSGHDR`
/// layout: `cmsg_len` as a pointer-sized integer, then level and type as `i32`, data aligned to
/// the pointer size). None when no such message is there or the buffer is malformed.
pub fn tos_from_cmsgs(control: &[u8]) -> Option<u8> {
    const IPPROTO_IP: i32 = 0;
    const IP_TOS: i32 = 3;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_TCLASS: i32 = 39;
    let word = std::mem::size_of::<usize>();
    let align = |n: usize| (n + word - 1) & !(word - 1);
    let hdr = word + 8;
    let data_at = align(hdr);
    let mut off = 0usize;
    while off + hdr <= control.len() {
        let len = usize::from_le_bytes(control[off..off + word].try_into().ok()?);
        let level = i32::from_le_bytes(control[off + word..off + word + 4].try_into().ok()?);
        let kind = i32::from_le_bytes(control[off + word + 4..off + word + 8].try_into().ok()?);
        if len < hdr || off + len > control.len() {
            return None;
        }
        if (level == IPPROTO_IP && kind == IP_TOS) || (level == IPPROTO_IPV6 && kind == IPV6_TCLASS)
        {
            // An INT (or a byte): the low byte comes first either way.
            return (off + data_at < off + len).then(|| control[off + data_at]);
        }
        off += align(len);
    }
    None
}

#[cfg(windows)]
mod win {
    use std::{ffi::c_void, io, net::UdpSocket, os::windows::io::AsRawSocket};

    // mswsock.h: _WSAIOW(IOC_VENDOR, 12)
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    const SOL_SOCKET: i32 = 0xffff;
    pub const SO_SNDBUF: i32 = 0x1001;
    pub const SO_RCVBUF: i32 = 0x1002;

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            routine: *mut c_void,
        ) -> i32;
        fn WSAGetLastError() -> i32;
        fn setsockopt(s: usize, level: i32, name: i32, val: *const u8, len: i32) -> i32;
    }

    fn last_error() -> io::Error {
        io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
    }

    pub fn connreset_off(socket: &UdpSocket) -> io::Result<()> {
        let off: u32 = 0;
        let mut returned = 0u32;
        let rc = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as usize,
                SIO_UDP_CONNRESET,
                &off as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(last_error())
        }
    }

    pub fn set_buf(socket: &UdpSocket, name: i32, bytes: usize) -> io::Result<()> {
        let v = bytes.min(i32::MAX as usize) as i32;
        let rc = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                SOL_SOCKET,
                name,
                &v as *const i32 as *const u8,
                std::mem::size_of::<i32>() as i32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(last_error())
        }
    }

    // b30: received TOS (ws2ipdef.h / mswsock.h).
    const IPPROTO_IP: i32 = 0;
    const IP_RECVTOS: i32 = 40;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_RECVTCLASS: i32 = 40;
    // _WSAIORW(IOC_WS2, 6)
    const SIO_GET_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0006;
    const WSAEMSGSIZE: i32 = 10040;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;

    #[repr(C)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    // WSAID_WSARECVMSG
    const WSAID_WSARECVMSG: Guid = Guid {
        d1: 0xf689_d7c8,
        d2: 0x6f1f,
        d3: 0x436b,
        d4: [0x8a, 0x53, 0xe5, 0x4f, 0xe3, 0x51, 0xc3, 0x22],
    };

    #[repr(C)]
    struct WsaBuf {
        len: u32,
        buf: *mut u8,
    }

    #[repr(C)]
    struct WsaMsg {
        name: *mut u8,
        namelen: i32,
        buffers: *mut WsaBuf,
        buffer_count: u32,
        control: WsaBuf,
        flags: u32,
    }

    type WsaRecvMsgFn =
        unsafe extern "system" fn(usize, *mut WsaMsg, *mut u32, *mut c_void, *mut c_void) -> i32;

    pub fn enable_recv_tos(socket: &UdpSocket) -> io::Result<()> {
        let (level, name) = match socket.local_addr()? {
            std::net::SocketAddr::V4(_) => (IPPROTO_IP, IP_RECVTOS),
            std::net::SocketAddr::V6(_) => (IPPROTO_IPV6, IPV6_RECVTCLASS),
        };
        let on: u32 = 1;
        let rc = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                level,
                name,
                &on as *const u32 as *const u8,
                std::mem::size_of::<u32>() as i32,
            )
        };
        if rc != 0 {
            return Err(last_error());
        }
        recv_msg_fn(socket).map(|_| ())
    }

    /// WSARecvMsg, looked up once through the first socket that asks.
    fn recv_msg_fn(socket: &UdpSocket) -> io::Result<WsaRecvMsgFn> {
        static FN: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        let f = *FN.get_or_init(|| {
            let mut f: usize = 0;
            let mut returned = 0u32;
            let rc = unsafe {
                WSAIoctl(
                    socket.as_raw_socket() as usize,
                    SIO_GET_EXTENSION_FUNCTION_POINTER,
                    &WSAID_WSARECVMSG as *const Guid as *const c_void,
                    std::mem::size_of::<Guid>() as u32,
                    &mut f as *mut usize as *mut c_void,
                    std::mem::size_of::<usize>() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            (rc == 0 && f != 0).then_some(f)
        });
        match f {
            Some(f) => Ok(unsafe { std::mem::transmute::<usize, WsaRecvMsgFn>(f) }),
            None => Err(io::Error::new(io::ErrorKind::Unsupported, "no WSARecvMsg")),
        }
    }

    fn sockaddr(b: &[u8]) -> Option<std::net::SocketAddr> {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
        if b.len() < 2 {
            return None;
        }
        let port = |b: &[u8]| u16::from_be_bytes([b[2], b[3]]);
        match u16::from_le_bytes([b[0], b[1]]) {
            AF_INET if b.len() >= 8 => Some(SocketAddr::new(
                Ipv4Addr::new(b[4], b[5], b[6], b[7]).into(),
                port(b),
            )),
            AF_INET6 if b.len() >= 28 => {
                let ip = <[u8; 16]>::try_from(&b[8..24]).ok()?;
                let flow = u32::from_le_bytes(b[4..8].try_into().ok()?);
                let scope = u32::from_le_bytes(b[24..28].try_into().ok()?);
                Some(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(ip),
                    port(b),
                    flow,
                    scope,
                )))
            }
            _ => None,
        }
    }

    pub fn recv_from_tos(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, std::net::SocketAddr, Option<u8>)> {
        let f = recv_msg_fn(socket)?;
        let mut name = [0u8; 128];
        // 8-byte aligned control buffer (WSACMSGHDR alignment).
        let mut control = [0u64; 16];
        let mut data = WsaBuf {
            len: buf.len().min(u32::MAX as usize) as u32,
            buf: buf.as_mut_ptr(),
        };
        let mut msg = WsaMsg {
            name: name.as_mut_ptr(),
            namelen: name.len() as i32,
            buffers: &mut data,
            buffer_count: 1,
            control: WsaBuf {
                len: std::mem::size_of_val(&control) as u32,
                buf: control.as_mut_ptr() as *mut u8,
            },
            flags: 0,
        };
        let mut n = 0u32;
        let rc = unsafe {
            f(
                socket.as_raw_socket() as usize,
                &mut msg,
                &mut n,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        let mut n = n as usize;
        if rc != 0 {
            let e = unsafe { WSAGetLastError() };
            if e != WSAEMSGSIZE {
                return Err(io::Error::from_raw_os_error(e));
            }
            // As std's recv_from: a datagram larger than the buffer is returned truncated.
            n = buf.len();
        }
        let name_len = (msg.namelen.max(0) as usize).min(name.len());
        let src = match sockaddr(&name[..name_len]) {
            Some(a) => a,
            None => socket.peer_addr()?,
        };
        let control_len = (msg.control.len as usize).min(std::mem::size_of_val(&control));
        let bytes = unsafe {
            std::slice::from_raw_parts(control.as_ptr() as *const u8, control_len)
        };
        Ok((n, src, super::tos_from_cmsgs(bytes)))
    }
}

#[cfg(target_os = "android")]
mod unix {
    use hbb_common::libc;
    use std::{io, net::UdpSocket, os::unix::io::AsRawFd};

    pub fn set_buf(socket: &UdpSocket, name: libc::c_int, bytes: usize) -> io::Result<()> {
        let v = bytes.min(libc::c_int::MAX as usize) as libc::c_int;
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                &v as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn lane_ip_gate() {
        let v4: IpAddr = "192.168.1.20".parse().unwrap();
        assert_eq!(lane_ip(v4), Ok(v4));
        let mapped = IpAddr::V6(Ipv4Addr::new(10, 0, 0, 7).to_ipv6_mapped());
        assert_eq!(lane_ip(mapped), Ok("10.0.0.7".parse().unwrap()));
        assert!(lane_ip("0.0.0.0".parse().unwrap()).is_err());
        assert!(lane_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).is_err());
        assert!(lane_ip("fe80::1".parse().unwrap()).is_err());
        assert!(lane_ip("8.8.8.8".parse().unwrap()).is_err());
        assert!(lane_ip("100.64.0.1".parse().unwrap()).is_err());
        assert!(lane_ip("127.0.0.1".parse().unwrap()).is_err());
        assert_eq!(
            lane_ip("fd00::5".parse().unwrap()),
            Ok("fd00::5".parse().unwrap())
        );
    }

    #[test]
    fn latency_wan_ip_gate() {
        let v4: IpAddr = "8.8.8.8".parse().unwrap();
        assert_eq!(wan_ip(v4), Ok(v4));
        let mapped = IpAddr::V6(Ipv4Addr::new(1, 2, 3, 4).to_ipv6_mapped());
        assert_eq!(wan_ip(mapped), Ok("1.2.3.4".parse().unwrap()));
        assert!(wan_ip("100.64.0.1".parse().unwrap()).is_ok());
        assert!(wan_ip("2001:db8::1".parse().unwrap()).is_ok());
        for bad in [
            "192.168.1.20",
            "10.0.0.1",
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "fe80::1",
            "fd00::5",
            "::",
            "::1",
        ] {
            assert!(wan_ip(bad.parse().unwrap()).is_err(), "{bad}");
        }
        assert_eq!(
            any_of_family("1.2.3.4".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
        assert!(any_of_family("2001:db8::1".parse().unwrap()).is_ipv6());
    }

    /// A stand-in rendezvous server answers the NAT query with a port; a foreign source's
    /// answer is ignored, and a silent server gives None after the wait.
    #[test]
    fn latency_nat_port_query() {
        use hbb_common::{
            protobuf::Message as _,
            rendezvous_proto::{rendezvous_message, RendezvousMessage, TestNatResponse},
        };
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = server.local_addr().unwrap();
        let foreign = UdpSocket::bind("127.0.0.1:0").unwrap();
        let lane = UdpSocket::bind("127.0.0.1:0").unwrap();
        let lane_addr = lane.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            let (n, src) = server.recv_from(&mut buf).unwrap();
            let req = RendezvousMessage::parse_from_bytes(&buf[..n]).unwrap();
            assert!(matches!(
                req.union,
                Some(rendezvous_message::Union::TestNatRequest(_))
            ));
            let answer = |port| {
                let mut m = RendezvousMessage::new();
                m.set_test_nat_response(TestNatResponse {
                    port,
                    ..Default::default()
                });
                m.write_to_bytes().unwrap()
            };
            foreign.send_to(&answer(1), src).unwrap();
            server.send_to(&answer(4242), src).unwrap();
            src
        });
        assert_eq!(
            nat_port(&lane, server_addr, Duration::from_secs(2)),
            Some(4242)
        );
        assert_eq!(t.join().unwrap(), lane_addr);
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();
        assert_eq!(
            nat_port(&lane, silent.local_addr().unwrap(), Duration::from_millis(200)),
            None
        );
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(rendezvous_udp("", "1.2.3.4".parse().unwrap()), None);
        assert_eq!(
            rendezvous_udp("127.0.0.1", "2001:db8::1".parse().unwrap()),
            None
        );
        assert_eq!(
            rendezvous_udp("127.0.0.1", "1.2.3.4".parse().unwrap()),
            Some(
                format!("127.0.0.1:{}", hbb_common::config::RENDEZVOUS_PORT)
                    .parse()
                    .unwrap()
            )
        );
        // Through the lookup thread.
        assert_eq!(
            rendezvous_udp("localhost:21116", "1.2.3.4".parse().unwrap()),
            Some("127.0.0.1:21116".parse().unwrap())
        );
    }

    #[test]
    fn latency_wan_overlay_peer_skips_nat_query() {
        for ip in ["100.64.0.1", "100.101.2.3", "100.127.255.254"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_shared_v4(ip), "{ip}");
            assert!(wan_ip(ip).is_ok(), "{ip} is still an internet lane peer");
            assert_eq!(rendezvous_udp("127.0.0.1", ip), None, "{ip}");
        }
        for ip in ["100.63.255.255", "100.128.0.1", "81.2.3.4"] {
            assert!(!is_shared_v4(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn latency_resolve_v4_forwarded_host() {
        assert_eq!(resolve_v4(""), None);
        assert_eq!(resolve_v4(" 81.2.3.4 "), Some("81.2.3.4".parse().unwrap()));
        assert_eq!(
            resolve_v4("::ffff:81.2.3.4"),
            Some("81.2.3.4".parse().unwrap())
        );
        assert_eq!(resolve_v4("2001:db8::1"), None);
        assert_eq!(resolve_v4("localhost"), Some("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn ip_bytes_round_trip() {
        for ip in ["192.168.0.2", "fd12::9"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(ip_from_bytes(&ip_to_bytes(ip)), Some(ip));
        }
        assert_eq!(ip_from_bytes(&[1, 2, 3]), None);
    }

    #[test]
    fn b30_net_tos_histogram_summary() {
        let mut h = TosHistogram::new();
        assert_eq!(h.summary(), "n=0 none=0 dscp=-");
        h.record(Some(0));
        h.record(Some(0));
        h.record(Some(34 << 2));
        h.record(Some((46 << 2) | 1));
        h.record(None);
        assert_eq!(h.total(), 5);
        assert_eq!(h.summary(), "n=5 none=1 dscp=0:2,34:1,46:1 ecn=1:1");
        h.clear();
        assert_eq!(h.total(), 0);
    }

    #[test]
    fn b30_net_tos_cmsg_parse() {
        let word = std::mem::size_of::<usize>();
        let cmsg = |level: i32, kind: i32, value: u32| {
            let mut v = Vec::new();
            v.extend_from_slice(&(word + 8 + 4).to_le_bytes()[..word]);
            v.extend_from_slice(&level.to_le_bytes());
            v.extend_from_slice(&kind.to_le_bytes());
            v.extend_from_slice(&value.to_le_bytes());
            while v.len() % word != 0 {
                v.push(0);
            }
            v
        };
        assert_eq!(tos_from_cmsgs(&cmsg(0, 3, 0x88)), Some(0x88));
        assert_eq!(tos_from_cmsgs(&cmsg(41, 39, 0xb8)), Some(0xb8));
        // Another message first (IP_PKTINFO), then the TOS.
        let mut two = cmsg(0, 19, 7);
        two.extend(cmsg(0, 3, 0x28));
        assert_eq!(tos_from_cmsgs(&two), Some(0x28));
        assert_eq!(tos_from_cmsgs(&[]), None);
        assert_eq!(tos_from_cmsgs(&cmsg(0, 19, 1)), None);
        // A length below the header size or past the buffer is refused, never looped on.
        let mut bad = cmsg(0, 3, 1);
        bad[..word].copy_from_slice(&1usize.to_le_bytes()[..word]);
        assert_eq!(tos_from_cmsgs(&bad), None);
        let mut long = cmsg(0, 3, 1);
        long[..word].copy_from_slice(&999usize.to_le_bytes()[..word]);
        assert_eq!(tos_from_cmsgs(&long), None);
    }

    /// A real loopback datagram through `recv_from_tos`: payload and source as `recv_from`, and
    /// the read timeout still applies.
    #[test]
    fn b30_net_tos_recv_loopback() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tos_on = enable_recv_tos(&rx);
        if cfg!(windows) {
            assert!(tos_on.is_ok(), "{tos_on:?}");
        }
        tx.send_to(b"hello", rx.local_addr().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 64];
        let (n, src, tos) = recv_from_tos(&rx, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(src, tx.local_addr().unwrap());
        eprintln!("loopback tos={tos:?}");
        rx.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let e = recv_from_tos(&rx, &mut buf).unwrap_err();
        assert!(is_timeout(&e), "{e:?}");
    }

    #[test]
    fn lane_clock_diff_wraps() {
        assert_eq!(us_diff(5, u32::MAX - 4), 10);
        assert_eq!(us_diff(10, 15), -5);
    }
}
