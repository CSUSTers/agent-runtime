use std::{fs, net::Ipv4Addr};

/// An address of this machine in a private network. The broker never connects to the loopback
/// network, so only this one can be used for a local server.
pub fn private_address() -> Option<Ipv4Addr> {
    let routes = fs::read_to_string("/proc/net/fib_trie").unwrap();
    let lines: Vec<&str> = routes.lines().collect();
    lines
        .windows(2)
        .filter(|pair| pair[1].trim() == "/32 host LOCAL")
        .filter_map(|pair| pair[0].trim().strip_prefix("|-- ")?.parse().ok())
        .find(Ipv4Addr::is_private)
}
