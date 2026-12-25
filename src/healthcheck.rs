use std::{
    io::{self, Read as _, Write as _},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(3);

/// Asks the runtime on this machine for `/healthz`. The images contain no HTTP client that a
/// container health check could use instead.
pub fn check(listen_addr: SocketAddr) -> io::Result<()> {
    let mut address = listen_addr;
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status_line = [0; 13];
    stream.read_exact(&mut status_line)?;
    if &status_line != b"HTTP/1.1 200 " {
        return Err(io::Error::other(
            "the runtime did not answer with status 200",
        ));
    }
    Ok(())
}
