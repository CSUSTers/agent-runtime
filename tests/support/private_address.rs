use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// The address of this machine in a private network. The broker never connects to the loopback
/// network, so only this one can be used for a local server.
pub fn private_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    // Sends nothing.
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().unwrap().ip() {
        IpAddr::V4(address) if address.is_private() => Some(address),
        _ => None,
    }
}
