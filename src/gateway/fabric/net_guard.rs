//! Connect-time local IP/CIDR policy and dedicated pooled local HTTP client.
//!
//! Allowing homelab hostnames (`https://ai-1.internal`, `https://studio.ts.net`)
//! without weakening `X-Octoroute-Privacy: local-only` requires checking the
//! resolved IP at socket-dial time so DNS rebinding can never steer a local-only
//! request onto a public address.

use reqwest::{
    Certificate, Client,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
};
use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    str::FromStr,
    sync::Arc,
};
use thiserror::Error;

/// Validated IPv4 or IPv6 CIDR prefix (e.g. `100.64.0.0/10` or `fd00::/8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IpCidr {
    network: IpAddr,
    prefix_len: u8,
}

impl IpCidr {
    /// Prefix length in bits (`0..=32` for IPv4, `0..=128` for IPv6).
    pub const fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// Whether `ip` falls inside this CIDR prefix (canonicalizing IPv4-mapped IPv6).
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - u32::from(self.prefix_len));
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - u32::from(self.prefix_len));
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.network, self.prefix_len)
    }
}

impl FromStr for IpCidr {
    type Err = IpCidrParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (addr_str, prefix_str) = input.split_once('/').ok_or(IpCidrParseError)?;
        let addr: IpAddr = addr_str.parse().map_err(|_| IpCidrParseError)?;
        let prefix_len: u8 = prefix_str.parse().map_err(|_| IpCidrParseError)?;
        let max_prefix = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix_len > max_prefix {
            return Err(IpCidrParseError);
        }
        let network = match addr {
            IpAddr::V4(v4) => {
                let mask = if prefix_len == 0 {
                    0
                } else {
                    u32::MAX << (32 - u32::from(prefix_len))
                };
                IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
            }
            IpAddr::V6(v6) => {
                let mask = if prefix_len == 0 {
                    0
                } else {
                    u128::MAX << (128 - u32::from(prefix_len))
                };
                IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
            }
        };
        Ok(Self {
            network,
            prefix_len,
        })
    }
}

/// Invalid CIDR notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("must be a valid IPv4 or IPv6 CIDR prefix such as `100.64.0.0/10`")]
pub struct IpCidrParseError;

/// Trusted destination IP policy for local-pool HTTP traffic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalIpPolicy {
    extra_cidrs: Vec<IpCidr>,
}

impl LocalIpPolicy {
    /// Construct a policy extending the built-in private ranges with operator CIDRs.
    pub fn new(extra_cidrs: Vec<IpCidr>) -> Self {
        Self { extra_cidrs }
    }

    /// Whether `ip` is permitted as a local-pool destination (canonicalizing IPv4-mapped IPv6).
    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let default_trusted = match ip {
            IpAddr::V4(address) => {
                address.is_loopback() || address.is_private() || address.is_link_local()
            }
            IpAddr::V6(address) => {
                address.is_loopback()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
            }
        };
        default_trusted || self.extra_cidrs.iter().any(|cidr| cidr.contains(ip))
    }

    /// Filter resolved socket addresses, rejecting the lookup if any address escapes policy.
    ///
    /// Failing closed when a hostname returns a mix of private and public records
    /// prevents split-horizon DNS drift from silently leaking local-only traffic.
    pub(crate) fn verify_addrs(&self, addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "local member hostname resolved to no addresses",
            ));
        }
        if addrs.iter().any(|socket| !self.is_trusted(socket.ip())) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local member resolved outside the trusted local IP policy",
            ));
        }
        Ok(addrs)
    }
}

/// Reqwest DNS resolver enforcing [`LocalIpPolicy`] on every local-pool dial.
struct LocalDnsResolver {
    policy: Arc<LocalIpPolicy>,
}

impl Resolve for LocalDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = Arc::clone(&self.policy);
        let host = name.as_str().to_string();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
                vec![SocketAddr::new(ip, 0)]
            } else {
                tokio::net::lookup_host((host.as_str(), 0))
                    .await
                    .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?
                    .collect()
            };
            let verified = policy
                .verify_addrs(resolved)
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(verified.into_iter());
            Ok(iter)
        })
    }
}

/// Errors while constructing the dedicated local-pool HTTP client.
#[derive(Debug, Error)]
pub enum LocalClientBuildError {
    #[error("could not read local CA certificate bundle")]
    ReadCaCert(#[source] io::Error),
    #[error("could not parse local CA certificate PEM bundle")]
    ParseCaCert(#[source] reqwest::Error),
    #[error("could not build local pooled HTTP client")]
    HttpClient(#[source] reqwest::Error),
}

/// Build the dedicated pooled HTTP client used by local pools.
///
/// Enforces connect-time IP verification against `policy`, refuses redirects,
/// ignores proxy environment variables, and optionally loads a private homelab
/// CA bundle that never leaks into the cloud-provider client.
pub(crate) fn build_local_http_client(
    policy: LocalIpPolicy,
    local_ca_cert_path: Option<&Path>,
) -> Result<Client, LocalClientBuildError> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .dns_resolver(Arc::new(LocalDnsResolver {
            policy: Arc::new(policy),
        }));
    if let Some(path) = local_ca_cert_path {
        let pem = std::fs::read(path).map_err(LocalClientBuildError::ReadCaCert)?;
        let certs =
            Certificate::from_pem_bundle(&pem).map_err(LocalClientBuildError::ParseCaCert)?;
        if certs.is_empty() {
            return Err(LocalClientBuildError::ReadCaCert(io::Error::new(
                io::ErrorKind::InvalidData,
                "local CA certificate bundle contained no PEM certificates",
            )));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(LocalClientBuildError::HttpClient)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_parses_ipv4_and_ipv6_and_matches_boundaries() {
        let tailscale: IpCidr = "100.64.0.0/10".parse().expect("tailscale cidr");
        assert_eq!(tailscale.prefix_len(), 10);
        assert_eq!(tailscale.to_string(), "100.64.0.0/10");
        assert!(tailscale.contains("100.64.0.1".parse().expect("ip")));
        assert!(tailscale.contains("100.127.255.254".parse().expect("ip")));
        assert!(!tailscale.contains("100.128.0.1".parse().expect("ip")));
        assert!(!tailscale.contains("8.8.8.8".parse().expect("ip")));
        assert!(!tailscale.contains("::1".parse().expect("ip")));

        // Host bits are masked to the canonical network prefix, and exact host prefixes (/32, /128) parse.
        let v4_masked: IpCidr = "100.64.0.5/24".parse().expect("v4 host-bit masking");
        assert_eq!(v4_masked.to_string(), "100.64.0.0/24");
        let v4_host: IpCidr = "100.64.0.5/32".parse().expect("v4 /32");
        assert_eq!(v4_host.prefix_len(), 32);
        assert!(v4_host.contains("100.64.0.5".parse().expect("ip")));
        assert!(!v4_host.contains("100.64.0.6".parse().expect("ip")));

        let v6: IpCidr = "fd12:3456:789a::5/48".parse().expect("v6 cidr");
        assert_eq!(v6.prefix_len(), 48);
        assert_eq!(v6.to_string(), "fd12:3456:789a::/48");
        assert!(v6.contains("fd12:3456:789a::1".parse().expect("ip")));
        assert!(v6.contains("fd12:3456:789a::5".parse().expect("ip")));
        assert!(!v6.contains("fd12:3456:789b::1".parse().expect("ip")));
        let v6_host: IpCidr = "fd12:3456::1/128".parse().expect("v6 /128");
        assert_eq!(v6_host.prefix_len(), 128);
        assert!(v6_host.contains("fd12:3456::1".parse().expect("ip")));

        assert!("100.64.0.0/33".parse::<IpCidr>().is_err());
        assert!("fd00::/129".parse::<IpCidr>().is_err());
        assert!("not-a-cidr".parse::<IpCidr>().is_err());
    }

    #[test]
    fn local_ip_policy_blocks_public_and_cgnat_unless_opted_in() {
        let default = LocalIpPolicy::default();
        assert!(default.is_trusted("127.0.0.1".parse().expect("ip")));
        assert!(default.is_trusted("192.168.1.20".parse().expect("ip")));
        assert!(default.is_trusted("10.0.0.5".parse().expect("ip")));
        assert!(default.is_trusted("169.254.1.1".parse().expect("ip")));
        assert!(default.is_trusted("::1".parse().expect("ip")));
        assert!(default.is_trusted("fd00::1".parse().expect("ip")));
        assert!(default.is_trusted("fe80::1".parse().expect("ip")));
        assert!(!default.is_trusted("100.64.0.10".parse().expect("ip")));
        assert!(!default.is_trusted("8.8.8.8".parse().expect("ip")));

        let with_ts = LocalIpPolicy::new(vec!["100.64.0.0/10".parse().expect("cidr")]);
        assert!(with_ts.is_trusted("100.64.0.10".parse().expect("ip")));
        assert!(with_ts.is_trusted("::ffff:100.64.0.10".parse().expect("mapped v6")));
        assert!(default.is_trusted("::ffff:127.0.0.1".parse().expect("mapped loopback")));
        assert!(!with_ts.is_trusted("::ffff:8.8.8.8".parse().expect("mapped public")));
        assert!(!with_ts.is_trusted("8.8.8.8".parse().expect("ip")));
    }

    #[test]
    fn verify_addrs_fails_closed_if_any_address_is_public() {
        let policy = LocalIpPolicy::default();
        let private = vec![SocketAddr::new("192.168.1.10".parse().expect("ip"), 8000)];
        assert_eq!(
            policy.verify_addrs(private.clone()).expect("private ok"),
            private
        );
        let mixed = vec![
            SocketAddr::new("192.168.1.10".parse().expect("ip"), 0),
            SocketAddr::new("1.1.1.1".parse().expect("ip"), 0),
        ];
        assert_eq!(
            policy.verify_addrs(mixed).expect_err("must reject").kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            policy.verify_addrs(Vec::new()).expect_err("empty").kind(),
            io::ErrorKind::AddrNotAvailable
        );

        let err = build_local_http_client(
            policy,
            Some(Path::new("/nonexistent/octoroute-missing-ca-bundle.pem")),
        )
        .expect_err("missing CA bundle must fail");
        assert!(matches!(err, LocalClientBuildError::ReadCaCert(_)));
    }
}
