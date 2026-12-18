//! Shared HTTP client configuration for all external requests.
//!
//! Docker's default bridge network has no IPv6 connectivity, but the system
//! DNS inside the container can still return IPv6 addresses for hosts. When a
//! container tries to connect over IPv6 on an IPv6-less bridge, the request
//! fails or behaves unreliably. Forcing IPv4 sidesesteps this everywhere
//! instead of relying on each module to remember the resolver.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// A reqwest DNS resolver that resolves hostnames to IPv4 addresses only.
#[derive(Clone)]
pub struct Ipv4OnlyResolver;

impl reqwest::dns::Resolve for Ipv4OnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            // Prefer IPv4 addresses; fall back to everything if no IPv4 is
            // found (so e.g. local IPv6-only services still resolve).
            let ipv4: Vec<std::net::SocketAddr> =
                addrs.iter().filter(|a| a.is_ipv4()).copied().collect();
            let chosen: Vec<std::net::SocketAddr> = if ipv4.is_empty() { addrs } else { ipv4 };
            let iter: Box<dyn Iterator<Item = std::net::SocketAddr> + Send> =
                Box::new(chosen.into_iter());
            Ok(iter)
        })
    }
}

fn build_client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .dns_resolver(Arc::new(Ipv4OnlyResolver))
        .build()
        .expect("Failed to build HTTP client")
}

/// Build a client with the shared IPv4-only resolver and a custom timeout.
/// Prefer [`shared_client`] unless a specific timeout is needed.
pub fn client_with_timeout(timeout_secs: u64) -> reqwest::Client {
    build_client(timeout_secs)
}

static SHARED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Shared 30s client with IPv4-only DNS resolution.
pub fn shared_client() -> &'static reqwest::Client {
    SHARED_CLIENT.get_or_init(|| build_client(30))
}
