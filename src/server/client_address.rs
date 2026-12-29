//! The address of a request's client, for the limits that treat-auth doesn't count itself: the rule is
//! the same as that of its `ClientAddress::forwarded`, which it keeps to itself.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use anyhow::Context as _;
use treat::axum::http::HeaderMap;

/// The addresses and networks of the reverse proxies (`--trusted-proxies`).
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies(Vec<(IpAddr, u8)>);

impl TrustedProxies {
    /// Reads addresses, such as `10.0.0.7`, and networks, such as `fd00::/8`.
    pub fn parse(proxies: &[String]) -> anyhow::Result<Self> {
        let network = |text: &String| {
            let (address, prefix) = match text.trim().split_once('/') {
                Some((address, prefix)) => (address, Some(prefix.parse().ok()?)),
                None => (text.trim(), None),
            };
            let address: IpAddr = address.parse().ok()?;
            let bits = if address.is_ipv4() { 32 } else { 128 };
            let prefix: u8 = prefix.unwrap_or(bits);
            // A mapped network is the IPv4 network of its last 32 bits.
            match address.to_canonical() {
                _ if prefix > bits => None,
                IpAddr::V4(v4) if address.is_ipv6() && prefix >= 96 => {
                    Some((IpAddr::V4(v4), prefix - 96))
                }
                _ => Some((address, prefix)),
            }
        };
        let networks = proxies.iter().map(|text| {
            network(text).with_context(|| format!("{text:?} is no address or network of a proxy"))
        });
        Ok(Self(networks.collect::<anyhow::Result<_>>()?))
    }

    fn contain(&self, address: IpAddr) -> bool {
        self.0.iter().any(|(network, prefix)| {
            let prefix = u32::from(*prefix);
            match (network, address) {
                (IpAddr::V4(network), IpAddr::V4(address)) => {
                    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
                    u32::from(*network) & mask == u32::from(address) & mask
                }
                (IpAddr::V6(network), IpAddr::V6(address)) => {
                    let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
                    u128::from(*network) & mask == u128::from(address) & mask
                }
                _ => false,
            }
        })
    }

    /// The client whose limits count for a request of `peer`: an address, or the /64 network of an
    /// IPv6 one. If `peer` is a proxy, it is the last address in `X-Forwarded-For` that is none; what
    /// comes before that one, the client may have written itself.
    pub fn client(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let mut client = peer.to_canonical();
        if self.contain(client) {
            let entries = headers.get_all("x-forwarded-for").iter();
            let entries = entries.flat_map(|value| value.to_str().unwrap_or_default().split(','));
            for entry in entries.rev() {
                let Some(address) = parse_entry(entry.trim()) else {
                    break;
                };
                client = address;
                if !self.contain(address) {
                    break;
                }
            }
        }
        match client {
            IpAddr::V4(_) => client,
            IpAddr::V6(v6) => Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX)).into(),
        }
    }
}

/// An address, which may have brackets or a port.
fn parse_entry(text: &str) -> Option<IpAddr> {
    let address = (text.parse().ok())
        .or_else(|| Some(text.parse::<SocketAddr>().ok()?.ip()))
        .or_else(|| text.strip_prefix('[')?.strip_suffix(']')?.parse().ok())?;
    Some(address.to_canonical())
}

#[cfg(test)]
mod tests {
    use treat::axum::http::HeaderValue;

    use super::*;

    #[test]
    fn only_a_proxy_names_the_client() {
        let proxies = ["127.0.0.0/8", "::1", "10.0.0.0/8", "::ffff:192.0.2.0/120"];
        let proxies = TrustedProxies::parse(&proxies.map(str::to_owned)).unwrap();
        for (peer, forwarded, client) in [
            ("203.0.113.9", &["198.51.100.1"][..], "203.0.113.9"),
            ("127.0.0.1", &[], "127.0.0.1"),
            ("127.0.0.1", &["198.51.100.1"], "198.51.100.1"),
            ("::ffff:127.0.0.1", &["198.51.100.1"], "198.51.100.1"),
            ("192.0.2.7", &["198.51.100.1"], "198.51.100.1"),
            // The client wrote the first one.
            ("127.0.0.1", &["1.1.1.1, 198.51.100.1"], "198.51.100.1"),
            (
                "127.0.0.1",
                &["1.1.1.1, 198.51.100.1, 10.0.0.2"],
                "198.51.100.1",
            ),
            (
                "127.0.0.1",
                &["1.1.1.1, 198.51.100.1", "10.0.0.2"],
                "198.51.100.1",
            ),
            (
                "127.0.0.1",
                &["198.51.100.1, nonsense, 10.0.0.2"],
                "10.0.0.2",
            ),
            ("127.0.0.1", &["198.51.100.1:443"], "198.51.100.1"),
            ("::1", &["[2001:db8:1:2:3::4]:443"], "2001:db8:1:2::"),
            ("::1", &["[2001:db8:1:2:5::6]"], "2001:db8:1:2::"),
        ] {
            let headers = (forwarded.iter())
                .map(|value| {
                    (
                        "x-forwarded-for".parse().unwrap(),
                        HeaderValue::from_static(value),
                    )
                })
                .fold(HeaderMap::new(), |mut headers, (name, value)| {
                    headers.append::<treat::axum::http::HeaderName>(name, value);
                    headers
                });
            let given = proxies.client(peer.parse().unwrap(), &headers);
            assert_eq!(
                given,
                client.parse::<IpAddr>().unwrap(),
                "{peer} {forwarded:?}"
            );
        }
        for bad in ["proxy", "10.0.0.0/33", "::/129", "10.0.0.0/x", ""] {
            assert!(TrustedProxies::parse(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }
}
