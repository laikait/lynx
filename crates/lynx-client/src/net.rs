//! Which addresses a server of ours may be sent to.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether an address is one of the open internet: not this machine, not a
/// network of someone's own, not a range set aside for something else. What
/// [`crate::Client::public_only`] insists on, so that a URL a user supplied
/// cannot reach a database, an admin page or a cloud's metadata endpoint.
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(a: Ipv4Addr) -> bool {
    let [o0, o1, o2, _] = a.octets();
    !(a.is_unspecified()
        || a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_documentation()
        || o0 == 0
        // Shared address space of carriers (100.64.0.0/10).
        || (o0 == 100 && (64..128).contains(&o1))
        // Protocol assignments (192.0.0.0/24) and benchmarking (198.18.0.0/15).
        || (o0 == 192 && o1 == 0 && o2 == 0)
        || (o0 == 198 && (o1 == 18 || o1 == 19))
        // Reserved (240.0.0.0/4).
        || o0 >= 240)
}

fn public_v6(a: Ipv6Addr) -> bool {
    // A v4 address in v6 clothes is judged as the v4 address it is.
    if let Some(v4) = a.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let s = a.segments();
    let embedded = |hi: u16, lo: u16| {
        let [a, b] = hi.to_be_bytes();
        let [c, d] = lo.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    if s[..6].iter().all(|&x| x == 0) {
        // ::, ::1 and the old IPv4-compatible form.
        return false;
    }
    // NAT64: the address inside is where it ends up.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6].iter().all(|&x| x == 0) {
        return public_v4(embedded(s[6], s[7]));
    }
    // 6to4 names an IPv4 address too.
    if s[0] == 0x2002 {
        return public_v4(embedded(s[1], s[2]));
    }
    !(a.is_multicast()
        // Unique local (fc00::/7), link local (fe80::/10), site local (fec0::/10).
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        // Local-use NAT64 (64:ff9b:1::/48), Teredo (2001::/32), documentation (2001:db8::/32).
        || (s[0] == 0x0064 && s[1] == 0xff9b)
        || (s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str) -> bool {
        is_public(text.parse().unwrap())
    }

    #[test]
    fn ordinary_addresses_are_public() {
        for ok in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(public(ok), "{ok}");
        }
    }

    #[test]
    fn this_machine_and_private_networks_are_not() {
        for no in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "2001::1",
        ] {
            assert!(!public(no), "{no}");
        }
        // Just outside the ranges.
        assert!(public("172.32.0.1") && public("100.128.0.1") && public("198.20.0.1"));
    }

    #[test]
    fn a_private_address_is_not_made_public_by_wrapping_it() {
        for no in [
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::",
            "::7f00:1",
        ] {
            assert!(!public(no), "{no}");
        }
        assert!(public("::ffff:8.8.8.8") && public("64:ff9b::808:808") && public("2002:808:808::"));
    }
}
