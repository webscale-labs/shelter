//! The host patterns of deploy hosts and secrets.
//!
//! Playpen's egress proxy reads the same patterns (`HostPattern` in `egress/policy.rs`), and an effect
//! with one that it refuses can't start. This crate also builds where Playpen doesn't, so the rules
//! are here again; a test of the server compares the two.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The canonical form of a pattern: `host`, `*.example.com` for its subdomains, or `[::1]`, each with
/// an optional `:port`. `None` for what Playpen refuses, and for `*`, which would stand for every host.
pub fn canonical_host_pattern(pattern: &str) -> Option<String> {
    let (host, port) = split_host_port(pattern)?;
    let port = match port {
        Some(port) => Some(port.parse::<u16>().ok().filter(|port| *port != 0)?),
        None => None,
    };
    let host = match host.strip_prefix("*.") {
        Some(domain) => {
            let domain = normalize_host(domain)?;
            if domain.parse::<IpAddr>().is_ok() {
                return None;
            }
            format!("*.{domain}")
        }
        None => normalize_host(host)?,
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Splits `host[:port]`, where an IPv6 address with a port has brackets.
fn split_host_port(text: &str) -> Option<(&str, Option<&str>)> {
    if text.starts_with('[') {
        let (host, rest) = text.split_at(text.find(']')? + 1);
        let port = match rest {
            "" => None,
            rest => Some(rest.strip_prefix(':')?),
        };
        return Some((host, port));
    }
    if text.parse::<Ipv6Addr>().is_ok() {
        return Some((text, None));
    }
    Some(match text.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    })
}

/// A lowercase DNS name without the dot at its end, or an IP address without brackets. `None` for
/// anything else, also for numbers that a resolver would take for an IPv4 address, such as `10.0.0`.
pub(crate) fn normalize_host(raw: &str) -> Option<String> {
    let address = match raw.strip_prefix('[') {
        Some(inner) => Some(inner.strip_suffix(']')?.parse::<Ipv6Addr>().ok()?),
        None => raw.parse::<Ipv6Addr>().ok(),
    };
    if let Some(address) = address {
        return Some(address.to_string());
    }
    let mut host = raw.to_ascii_lowercase();
    if host.ends_with('.') {
        host.pop();
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Some(host);
    }
    let valid = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if host.len() > 253 || !host.split('.').all(valid) {
        return None;
    }
    let last = host.rsplit('.').next()?;
    let hex = last.strip_prefix("0x");
    if last.bytes().all(|b| b.is_ascii_digit())
        || hex.is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(host)
}

/// The host and the port of a canonical pattern; `None` for one that names none.
pub fn split_pattern(pattern: &str) -> (&str, Option<u16>) {
    if let Some((address, rest)) = pattern
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        let port = rest.strip_prefix(':').and_then(|port| port.parse().ok());
        return (address, port);
    }
    match pattern.split_once(':') {
        Some((host, port)) => (host, port.parse().ok()),
        None => (pattern, None),
    }
}

/// Whether a canonical `pattern` covers `host:port`, as in Playpen's proxy: without a port it stands for
/// 80 and 443.
pub fn covers(pattern: &str, host: &str, port: u16) -> bool {
    let (name, wanted) = split_pattern(pattern);
    wanted.map_or(matches!(port, 80 | 443), |wanted| wanted == port)
        && match name.strip_prefix("*.") {
            Some(domain) => host
                .strip_suffix(domain)
                .is_some_and(|rest| rest.len() > 1 && rest.ends_with('.')),
            None => name == host,
        }
}
