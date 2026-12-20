//! Socket helpers for SSDP multicast and unicast UDP.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// Create a non-blocking UDP socket with address/port reuse enabled.
///
/// Port reuse is required for SSDP port 1900 because multiple UPnP
/// applications (and the OS SSDP service on Windows) may listen on it.
pub fn bind_udp_reuse(addr: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))))]
    {
        let _ = socket.set_reuse_port(true);
    }
    if addr.is_ipv6() {
        let _ = socket.set_only_v6(false);
    }
    socket.bind(&SockAddr::from(addr))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Create an unbound/ephemeral non-blocking IPv4 socket configured for
/// multicast sending on `interface`.
pub fn make_multicast_sender(interface: Ipv4Addr, ttl: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))?;
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(ttl.clamp(1, 255))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Create the SSDP multicast listener/advertiser socket bound to
/// `0.0.0.0:port` and joined to `group` on `interface`.
pub fn make_multicast_listener(
    port: u16,
    group: Ipv4Addr,
    interface: Ipv4Addr,
    ttl: u32,
) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))))]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        port,
    )))?;
    socket.join_multicast_v4(&group, &interface)?;
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(ttl.clamp(1, 255))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Create an IPv6 link-local multicast sender for SSDP (`FF02::C`).
///
/// Returns an error on systems where IPv6 is unavailable; callers treat IPv6
/// discovery as best-effort.
pub fn make_multicast_sender_v6(interface_index: u32, hop_limit: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_only_v6(true)?;
    socket.bind(&SockAddr::from(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        0,
        0,
        0,
    )))?;
    socket.set_multicast_if_v6(interface_index)?;
    socket.set_multicast_loop_v6(true)?;
    socket.set_multicast_hops_v6(hop_limit.clamp(1, 255))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Best-effort IPv6 SSDP listener. Joined on `interface_index` for `FF02::C`.
pub fn make_multicast_listener_v6(port: u16, interface_index: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))))]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.set_only_v6(true)?;
    socket.bind(&SockAddr::from(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        port,
        0,
        0,
    )))?;
    let group = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x000c);
    socket.join_multicast_v6(&group, interface_index)?;
    socket.set_multicast_if_v6(interface_index)?;
    socket.set_multicast_loop_v6(true)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Quick check whether an IPv4 multicast group can be joined on the interface.
/// Used by diagnostics; the socket is closed immediately.
pub fn probe_multicast_join(port: u16, group: Ipv4Addr, interface: Ipv4Addr) -> io::Result<()> {
    let _socket = make_multicast_listener(port, group, interface, 2)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_bind_works() {
        let sock = bind_udp_reuse("127.0.0.1:0".parse().unwrap());
        assert!(sock.is_ok());
    }
}
