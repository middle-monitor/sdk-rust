//! Caller address resolution for the HTTP middlewares.

use std::net::{IpAddr, Ipv6Addr};

use crate::config::{ClientIpMode, Config};

/// Read in order, before falling back to the socket address. Behind a proxy
/// (Caddy, nginx, Cloudflare) the socket only ever shows the proxy.
const FORWARDED_HEADERS: [&str; 4] = [
    "cf-connecting-ip",
    "true-client-ip",
    "x-forwarded-for",
    "x-real-ip",
];

/// Returns the caller address to record for this request, already reduced to what
/// `cfg.client_ip` allows. Empty means nothing is recorded — an unparseable
/// address is dropped rather than stored raw.
pub fn resolve_client_ip<F>(cfg: &Config, header: F, peer: Option<IpAddr>) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if cfg.client_ip == ClientIpMode::Off {
        return String::new();
    }

    let raw = match forwarded_client_ip(&header) {
        Some(v) => v,
        None => match peer {
            Some(ip) => ip.to_string(),
            None => return String::new(),
        },
    };

    let ip: IpAddr = match raw.trim().trim_matches(|c| c == '[' || c == ']').parse() {
        Ok(ip) => ip,
        Err(_) => return String::new(),
    };

    // A dual-stack socket hands an IPv4 address over in its mapped form; without
    // unmapping it the anonymised value would keep the whole address.
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };

    if cfg.client_ip == ClientIpMode::Full {
        return ip.to_string();
    }
    anonymize(ip)
}

/// Returns the first address a proxy put in the request, or `None`.
fn forwarded_client_ip<F>(header: &F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    for name in FORWARDED_HEADERS {
        let value = match header(name) {
            Some(v) => v,
            None => continue,
        };
        // x-forwarded-for is a chain: the client is the leftmost entry.
        let first = value.split(',').next().unwrap_or("").trim().to_string();
        if !first.is_empty() {
            return Some(first);
        }
    }
    None
}

/// Zeroes the host part: the last octet of an IPv4 address, the last 80 bits of an
/// IPv6 one (the /48 a subscriber is assigned).
fn anonymize(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.0", o[0], o[1], o[2])
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::new_config;

    fn cfg_with(mode: ClientIpMode) -> Config {
        let mut cfg = new_config("http://localhost:19999".to_string(), "svc".to_string(), None);
        cfg.client_ip = mode;
        cfg
    }

    fn headers(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| {
            owned
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        }
    }

    fn peer() -> Option<IpAddr> {
        Some("192.0.2.1".parse().unwrap())
    }

    /// Behind a proxy the socket only shows the proxy, so reading it alone labels
    /// every request with the reverse proxy and the scanner signal is lost.
    #[test]
    fn prefers_forwarded_over_socket() {
        let cfg = cfg_with(ClientIpMode::Full);
        let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
            (
                vec![
                    ("cf-connecting-ip", "203.0.113.7"),
                    ("x-forwarded-for", "198.51.100.4"),
                ],
                "203.0.113.7",
            ),
            (
                vec![("x-forwarded-for", "203.0.113.7, 198.51.100.4, 127.0.0.1")],
                "203.0.113.7",
            ),
            (vec![("x-real-ip", "203.0.113.7")], "203.0.113.7"),
            (vec![], "192.0.2.1"),
        ];
        for (pairs, want) in cases {
            assert_eq!(resolve_client_ip(&cfg, headers(&pairs), peer()), want);
        }
    }

    /// The default must not store an address that identifies a person: only the
    /// network it came from, which still makes two hits the same recognisable scan.
    #[test]
    fn anonymized_by_default() {
        let cfg = new_config("http://localhost:19999".to_string(), "svc".to_string(), None);
        assert_eq!(cfg.client_ip, ClientIpMode::Anonymized);
        assert_eq!(
            resolve_client_ip(&cfg, headers(&[("x-forwarded-for", "203.0.113.42")]), None),
            "203.0.113.0"
        );
        assert_eq!(
            resolve_client_ip(
                &cfg,
                headers(&[("x-forwarded-for", "2001:db8:1234:5678::1")]),
                None
            ),
            "2001:db8:1234::"
        );
    }

    /// A dual-stack socket hands IPv4 over in its mapped form; without unmapping it
    /// the anonymised value would keep the whole address in the last 32 bits.
    #[test]
    fn unmaps_ipv4_mapped_ipv6() {
        let cfg = cfg_with(ClientIpMode::Anonymized);
        assert_eq!(
            resolve_client_ip(&cfg, headers(&[("x-real-ip", "::ffff:203.0.113.42")]), None),
            "203.0.113.0"
        );
    }

    /// A deployment that turns collection off must not leak the address through the
    /// socket fallback.
    #[test]
    fn off_records_nothing() {
        let cfg = cfg_with(ClientIpMode::Off);
        assert_eq!(
            resolve_client_ip(&cfg, headers(&[("x-forwarded-for", "203.0.113.42")]), peer()),
            ""
        );
    }

    /// A forwarded header is caller-controlled: anything that is not an address is
    /// dropped, so the attribute never carries injected text.
    #[test]
    fn unparseable_is_dropped() {
        let cfg = cfg_with(ClientIpMode::Full);
        assert_eq!(
            resolve_client_ip(&cfg, headers(&[("x-forwarded-for", "not-an-ip")]), None),
            ""
        );
    }
}
