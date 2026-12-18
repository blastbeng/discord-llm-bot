//! Shared HTTP client configuration for all external requests.
//!
//! Docker's default bridge network has no IPv6 connectivity, but the system
//! DNS inside the container can still return IPv6 addresses for hosts. Forcing
//! IPv4 through one shared resolver avoids intermittent failures everywhere.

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

pub fn client_with_timeout(timeout_secs: u64) -> reqwest::Client {
    build_client(timeout_secs)
}

static SHARED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

pub fn shared_client() -> &'static reqwest::Client {
    SHARED_CLIENT.get_or_init(|| build_client(30))
}
