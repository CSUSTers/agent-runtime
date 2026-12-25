use super::{ResolveError, Resolver};
use hickory_resolver::{
    TokioResolver,
    config::{LookupIpStrategy, NameServerConfig, ResolveHosts, ResolverConfig},
    net::{NetError, runtime::TokioRuntimeProvider},
    proto::rr::Name,
};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

#[derive(Clone)]
pub struct DedicatedResolver(TokioResolver);

impl DedicatedResolver {
    /// The caller gives up after `timeout`.
    pub fn new(servers: &[SocketAddr], timeout: Duration) -> Result<Self, NetError> {
        let mut config = ResolverConfig::default();
        for socket_addr in servers {
            let mut name_server = NameServerConfig::udp_and_tcp(socket_addr.ip());
            for connection in &mut name_server.connections {
                connection.port = socket_addr.port();
            }
            config.add_name_server(name_server);
        }
        let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::new());
        let options = builder.options_mut();
        options.use_hosts_file = ResolveHosts::Never;
        options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
        // A lookup waits for the IPv4 and the IPv6 addresses and tries twice. Both tries have to
        // end before the caller gives up, because a server may be down or drop the queries for
        // IPv6 addresses.
        options.timeout = timeout / 3;
        options.attempts = 1;
        options.cache_size = 0;
        Ok(Self(builder.build()?))
    }
}

impl fmt::Debug for DedicatedResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DedicatedResolver")
    }
}

impl Resolver for DedicatedResolver {
    async fn resolve_all(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        // Unlike &str, a name in ASCII may contain underscores.
        let name = Name::from_ascii(host).map_err(|_| ResolveError::Failed)?;
        let lookup = self.0.lookup_ip(name).await.map_err(|error| match error {
            NetError::Timeout => ResolveError::Timeout,
            _ => ResolveError::Failed,
        })?;
        Ok(lookup.iter().collect())
    }
}
