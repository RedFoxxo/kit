//! Where kit may fetch an image URL from. An `image` prop can name any http(s) URL
//! (a prompt injection could aim it at the user's network), so kit refuses addresses
//! that are not the public internet or the user's own machine: private LAN ranges,
//! link-local (including the 169.254.169.254 cloud metadata address), unique-local
//! and carrier-grade NAT addresses. Loopback stays allowed (a local dev server).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// Why kit refuses to connect to this address, or `None` when it may.
pub fn forbidden(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => forbidden_v4(v4),
        IpAddr::V6(v6) => forbidden_v6(v6),
    }
}

fn forbidden_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let [a, b, ..] = ip.octets();
    if ip.is_loopback() {
        None
    } else if ip == Ipv4Addr::new(169, 254, 169, 254) || ip == Ipv4Addr::new(100, 100, 100, 200) {
        Some("a cloud metadata address")
    } else if ip.is_link_local() {
        Some("a link-local address")
    } else if ip.is_private() {
        Some("a private network address")
    } else if a == 100 && (64..128).contains(&b) {
        Some("a carrier-grade NAT address")
    } else if ip.is_unspecified() || a == 0 {
        Some("an unspecified address")
    } else if ip.is_broadcast() || ip.is_multicast() {
        Some("a broadcast or multicast address")
    } else {
        None
    }
}

fn forbidden_v6(ip: Ipv6Addr) -> Option<&'static str> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return forbidden_v4(v4);
    }
    let first = ip.segments()[0];
    if ip.is_loopback() {
        None
    } else if ip.is_unspecified() {
        Some("an unspecified address")
    } else if first & 0xffc0 == 0xfe80 {
        Some("a link-local address")
    } else if first & 0xfe00 == 0xfc00 {
        Some("a unique-local address")
    } else if ip.is_multicast() {
        Some("a multicast address")
    } else {
        None
    }
}

/// An error for a URL that must not be fetched: a scheme other than http(s), or a host
/// written as a forbidden IP address. Host names are checked when kit resolves them.
pub fn check_url(url: &url::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{} is not an http(s) URL", url.scheme()));
    }
    let literal = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err("no host in the URL".into()),
    };
    match literal.and_then(forbidden) {
        Some(why) => Err(format!(
            "refused: {} is {why}",
            url.host_str().unwrap_or("the host")
        )),
        None => Ok(()),
    }
}

/// Addresses of `host`, minus the forbidden ones; an error when nothing is left.
pub async fn public_addresses(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .collect();
    if found.is_empty() {
        return Err(format!("cannot resolve {host}"));
    }
    let allowed: Vec<SocketAddr> = found
        .iter()
        .copied()
        .filter(|a| forbidden(a.ip()).is_none())
        .collect();
    match (
        allowed.is_empty(),
        found.first().and_then(|a| forbidden(a.ip())),
    ) {
        (true, Some(why)) => Err(format!("refused: {host} resolves to {why}")),
        _ => Ok(allowed),
    }
}

/// Resolves names for the connection itself, so a name that answers with a private
/// address at connection time (DNS rebinding) is refused as well.
pub struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses = public_addresses(name.as_str(), 0)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(text: &str) -> bool {
        forbidden(text.parse().unwrap()).is_some()
    }

    #[test]
    fn allows_public_and_loopback_addresses() {
        for ok in [
            "93.184.216.34",
            "8.8.8.8",
            "127.0.0.1",
            "::1",
            "2606:4700::1111",
        ] {
            assert!(!refused(ok), "{ok}");
        }
    }

    #[test]
    fn refuses_private_link_local_unique_local_and_metadata_addresses() {
        for bad in [
            "10.0.0.5",
            "172.16.3.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.0.1",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "fe80::1",
            "febf::1",
            "fc00::1",
            "fd00:ec2::254",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(refused(bad), "{bad}");
        }
        assert!(!refused("172.32.0.1") && !refused("::ffff:8.8.8.8"));
    }

    #[test]
    fn checks_the_literal_host_of_a_url() {
        let check = |u: &str| check_url(&url::Url::parse(u).unwrap());
        assert!(check("https://example.com/a.png").is_ok());
        assert!(check("http://127.0.0.1:8080/a.png").is_ok());
        assert!(check("http://[::1]/a.png").is_ok());
        assert!(
            check("http://192.168.0.10/a.png")
                .unwrap_err()
                .contains("private")
        );
        assert!(
            check("http://[fe80::1]/")
                .unwrap_err()
                .contains("link-local")
        );
        assert!(
            check("http://[fd12::1]/")
                .unwrap_err()
                .contains("unique-local")
        );
        assert!(
            check("http://169.254.169.254/latest/meta-data")
                .unwrap_err()
                .contains("metadata")
        );
        assert!(
            check("ftp://example.com/a")
                .unwrap_err()
                .contains("not an http")
        );
    }

    #[tokio::test]
    async fn resolves_localhost_but_refuses_a_name_for_a_private_address() {
        assert!(!public_addresses("localhost", 80).await.unwrap().is_empty());
        // An IP literal resolves to itself without a lookup.
        let error = public_addresses("10.1.2.3", 80).await.unwrap_err();
        assert!(error.contains("private network"), "{error}");
    }
}
