//! Who a request is from when proxies stand in front, following LPHP.
//!
//! `X-Forwarded-For` is believed only from a proxy listed in
//! `http.trusted_proxies`; anybody else could name any address in it.

use std::net::{IpAddr, SocketAddr};

use http::HeaderMap;
use lynx_core::{Error, Result};

/// Addresses and CIDR blocks. A block of everything is refused: a list that
/// names every address is a mistake in a setting that means to be narrow.
#[derive(Clone, Default)]
pub struct IpSet(Vec<(IpAddr, u8)>);

impl IpSet {
    /// `setting` names where the entries came from, for the message about one that
    /// cannot be read.
    pub fn parse(entries: &[String], setting: &str) -> Result<Self> {
        entries
            .iter()
            .map(|entry| {
                block(entry)
                    .ok_or_else(|| Error::boot(format!("{setting}: \"{entry}\" is not an address or a block of them")))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        let address = address.to_canonical();
        self.0.iter().any(|block| within(*block, address))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// All the entries of several sets as one.
    pub fn from_sets(sets: impl IntoIterator<Item = Self>) -> Self {
        Self(sets.into_iter().flat_map(|s| s.0).collect())
    }
}

/// Whose `X-Forwarded-For` is believed. None by default.
#[derive(Clone, Default)]
pub struct TrustedProxies(IpSet);

// A block as its network address and prefix length.
fn block(text: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let address: IpAddr = address.trim().parse().ok()?;
    let width = if address.is_ipv4() { 32 } else { 128 };
    let prefix = match prefix {
        Some(prefix) => prefix.trim().parse().ok()?,
        None => width,
    };
    // A prefix of 0 would trust every address.
    (1..=width).contains(&prefix).then_some((address, prefix))
}

fn within((network, prefix): (IpAddr, u8), address: IpAddr) -> bool {
    match (network, address) {
        (IpAddr::V4(n), IpAddr::V4(a)) => (n.to_bits() ^ a.to_bits()) >> (32 - u32::from(prefix)) == 0,
        (IpAddr::V6(n), IpAddr::V6(a)) => (n.to_bits() ^ a.to_bits()) >> (128 - u32::from(prefix)) == 0,
        _ => false,
    }
}

// An entry of the header, which may carry a port.
fn forwarded(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let bare = entry
        .strip_prefix('[')
        .and_then(|e| e.strip_suffix(']'))
        .unwrap_or(entry);
    bare.parse()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .map(|a: IpAddr| a.to_canonical())
}

impl TrustedProxies {
    /// An entry that cannot be read, or that trusts everybody, is an error.
    pub fn parse(entries: &[String]) -> Result<Self> {
        IpSet::parse(entries, "http.trusted_proxies").map(Self)
    }

    fn contains(&self, address: IpAddr) -> bool {
        self.0.contains(address)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `peer` is a proxy that is trusted: what it forwards, such as a
    /// visitor's country, is believed. Anything else is whatever the client wrote.
    pub fn trusts(&self, peer: IpAddr) -> bool {
        self.contains(peer.to_canonical())
    }

    /// Whether a trusted proxy says the request reached it over HTTPS. The server
    /// itself speaks plain HTTP, so nothing else can tell.
    pub fn https(&self, peer: IpAddr, headers: &HeaderMap) -> bool {
        self.contains(peer.to_canonical())
            && headers
                .get_all("x-forwarded-proto")
                .iter()
                .next_back()
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"https"))
    }

    /// The host the visitor asked the proxy for, from `X-Forwarded-Host`. The
    /// last entry is the nearest proxy's. `None` from anybody else, and for a
    /// value that is not a host name with an optional port.
    pub fn host(&self, peer: IpAddr, headers: &HeaderMap) -> Option<String> {
        if !self.contains(peer.to_canonical()) {
            return None;
        }
        let value = headers.get_all("x-forwarded-host").iter().next_back()?.to_str().ok()?;
        let host = value.rsplit(',').next()?.trim();
        let valid = !host.is_empty()
            && host.len() <= 255
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
        valid.then(|| host.to_ascii_lowercase())
    }

    /// The client behind `peer`. Each proxy appends the address it heard from, so
    /// the header is read from the right, up to the first address that is not a
    /// trusted proxy. What is left of that was written by the client.
    pub fn client(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let mut client = peer.to_canonical();
        if !self.contains(client) {
            return client;
        }
        let values: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| v.to_str().unwrap_or("?"))
            .collect();
        for entry in values.iter().rev().flat_map(|v| v.rsplit(',')) {
            let Some(address) = forwarded(entry) else {
                break;
            };
            client = address;
            if !self.contains(address) {
                break;
            }
        }
        client
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(entries: &[&str]) -> Result<TrustedProxies> {
        TrustedProxies::parse(&entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>())
    }

    fn client(trusted: &[&str], peer: &str, header: &[&str]) -> String {
        let mut headers = HeaderMap::new();
        for value in header {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        proxies(trusted)
            .unwrap()
            .client(peer.parse().unwrap(), &headers)
            .to_string()
    }

    #[test]
    fn the_header_is_believed_only_from_a_trusted_proxy() {
        assert_eq!(client(&[], "10.0.0.1", &["203.0.113.9"]), "10.0.0.1");
        assert_eq!(
            client(&["10.0.0.0/8"], "198.51.100.1", &["203.0.113.9"]),
            "198.51.100.1"
        );
        assert_eq!(client(&["10.0.0.0/8"], "10.0.0.1", &["203.0.113.9"]), "203.0.113.9");
        assert_eq!(
            client(&["10.0.0.1"], "::ffff:10.0.0.1", &["203.0.113.9"]),
            "203.0.113.9"
        );
        assert_eq!(
            client(&["2001:db8::/32"], "2001:db8::1", &["[2001:db9::7]:443"]),
            "2001:db9::7"
        );
    }

    #[test]
    fn it_is_read_from_the_right_past_trusted_proxies_only() {
        let trusted = ["10.0.0.0/8"];

        let spoofed = ["1.2.3.4, 203.0.113.9:51234, 10.0.0.2"];
        assert_eq!(client(&trusted, "10.0.0.1", &spoofed), "203.0.113.9");
        assert_eq!(client(&trusted, "10.0.0.1", &["1.2.3.4", "203.0.113.9"]), "203.0.113.9");
        assert_eq!(
            client(&trusted, "10.0.0.1", &["1.2.3.4, nonsense, 10.0.0.2"]),
            "10.0.0.2"
        );
        assert_eq!(client(&trusted, "10.0.0.1", &["10.0.0.3, 10.0.0.2"]), "10.0.0.3");
        assert_eq!(client(&trusted, "10.0.0.1", &[]), "10.0.0.1");
    }

    #[test]
    fn the_forwarded_host_is_believed_only_from_a_trusted_proxy() {
        let trusted = proxies(&["10.0.0.0/8"]).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-host", "Shop.Example.com".parse().unwrap());
        assert_eq!(
            trusted.host("10.0.0.1".parse().unwrap(), &headers).as_deref(),
            Some("shop.example.com")
        );
        assert_eq!(trusted.host("198.51.100.1".parse().unwrap(), &headers), None);
        // The nearest proxy's entry is the last.
        headers.insert("x-forwarded-host", "evil.test, shop.example.com:8443".parse().unwrap());
        assert_eq!(
            trusted.host("10.0.0.1".parse().unwrap(), &headers).as_deref(),
            Some("shop.example.com:8443")
        );
        for bad in ["", "a b", "a/b", "x@y", "a_b"] {
            headers.insert("x-forwarded-host", bad.parse().unwrap());
            assert_eq!(trusted.host("10.0.0.1".parse().unwrap(), &headers), None, "{bad}");
        }
    }

    #[test]
    fn only_a_trusted_proxy_can_say_https() {
        let trusted = proxies(&["10.0.0.0/8"]).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", "https".parse().unwrap());

        assert!(trusted.https("10.0.0.1".parse().unwrap(), &headers));
        assert!(!trusted.https("198.51.100.1".parse().unwrap(), &headers));
        headers.append("x-forwarded-proto", "http".parse().unwrap());
        assert!(!trusted.https("10.0.0.1".parse().unwrap(), &headers));
    }

    #[test]
    fn unreadable_entries_and_everybody_are_refused() {
        for bad in ["", "proxy.local", "10.0.0.0/33", "10.0.0.0/", "0.0.0.0/0", "::/0"] {
            assert!(proxies(&[bad]).is_err(), "{bad}");
        }
    }
}
