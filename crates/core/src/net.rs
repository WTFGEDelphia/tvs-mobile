//! SSRF address policy.
//!
//! `IpAddr::is_global` is still nightly-only, so global routability is
//! decided by a hand-written deny table following the IANA IPv4/IPv6
//! Special-Purpose Registries. The same pure function is shared by the URL
//! layer (IP literals never reach the DNS resolver) and the resolver layer
//! (any non-global answer rejects the whole reply, closing DNS-rebinding
//! TOCTOU). When `is_global` stabilises the implementation can be swapped
//! without changing these tests.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether `addr` is a globally routable unicast address we may dial.
#[must_use]
pub fn is_globally_routable(addr: IpAddr) -> bool {
    // to_canonical (stable since Rust 1.75) expands only the IPv4-mapped
    // form ::ffff:a.b.c.d. IPv4-compatible ::/96 is denied as a block
    // below rather than converted, to avoid semantic confusion.
    match addr.to_canonical() {
        IpAddr::V4(v4) => v4_is_global(v4),
        IpAddr::V6(v6) => v6_is_global(v6),
    }
}

// One row per registry entry reads better than nested or-patterns.
#[expect(clippy::unnested_or_patterns, reason = "one row per registry entry")]
fn v4_is_global(addr: Ipv4Addr) -> bool {
    let [a, b, c, _] = addr.octets();
    !matches!(
        (a, b, c),
        (0, _, _)                        // 0.0.0.0/8 "this host"
        | (10, _, _)                     // 10.0.0.0/8 private
        | (100, 64..=127, _)             // 100.64.0.0/10 CGNAT
        | (127, _, _)                    // 127.0.0.0/8 loopback
        | (169, 254, _)                  // 169.254.0.0/16 link-local
        | (172, 16..=31, _)              // 172.16.0.0/12 private
        | (192, 0, 0)                    // 192.0.0.0/24 IETF special
        | (192, 0, 2)                    // 192.0.2.0/24 TEST-NET-1
        | (192, 88, 99)                  // 192.88.99.0/24 deprecated 6to4 relay
        | (192, 168, _)                  // 192.168.0.0/16 private
        | (198, 18..=19, _)              // 198.18.0.0/15 benchmarking
        | (198, 51, 100)                 // 198.51.100.0/24 TEST-NET-2
        | (203, 0, 113)                  // 203.0.113.0/24 TEST-NET-3
        | (224..=239, _, _)              // 224.0.0.0/4 multicast
        | (240..=255, _, _) // 240.0.0.0/4 reserved + broadcast
    )
}

#[expect(clippy::unnested_or_patterns, reason = "one row per registry entry")]
fn v6_is_global(addr: Ipv6Addr) -> bool {
    let seg = addr.segments();
    // Embedded-IPv4 transition forms are judged by the embedded address.
    if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        // 64:ff9b::/96 NAT64 well-known prefix.
        return v4_is_global(embedded_v4(&seg));
    }
    if seg[0] == 0x2002 {
        // 2002::/16 6to4; embedded v4 sits in segments 1..3.
        let [a, b] = seg[1].to_be_bytes();
        let [c, d] = seg[2].to_be_bytes();
        let v4 = Ipv4Addr::new(a, b, c, d);
        return v4_is_global(v4);
    }
    // Note: 2001::/23 is denied as a whole on purpose, even though some
    // sub-ranges (AMT, AS112, ORCHIDv2) are globally reachable — no CMS
    // source lives there, conservative is fine.
    !matches!(
        seg,
        [0, 0, 0, 0, 0, 0, _, _]                 // ::/96 IPv4-compatible (incl. ::, ::1)
        | [0x0064, 0xff9b, 0x0001, _, _, _, _, _] // 64:ff9b:1::/48 local-use NAT64
        | [0x0100, 0, 0, 0, _, _, _, _]           // 100::/64 discard-only
        | [0x0100, 0, 0, 0x0001, _, _, _, _]      // 100:0:0:1::/64 dummy prefix (RFC 9780)
        | [0x2001, 0x0000..=0x01ff, _, _, _, _, _, _] // 2001::/23 IETF special
        | [0x2001, 0x0db8, _, _, _, _, _, _]      // 2001:db8::/32 documentation
        | [0x3fff, 0x0000..=0x0fff, _, _, _, _, _, _] // 3fff::/20 documentation (RFC 9637)
        | [0x5f00, _, _, _, _, _, _, _]           // 5f00::/16 SRv6 SIDs
        | [0xfc00..=0xfdff, _, _, _, _, _, _, _]  // fc00::/7 unique-local
        | [0xfe80..=0xfebf, _, _, _, _, _, _, _]  // fe80::/10 link-local
        | [0xfec0..=0xfeff, _, _, _, _, _, _, _]  // fec0::/10 deprecated site-local
        | [0xff00..=0xffff, _, _, _, _, _, _, _] // ff00::/8 multicast
    )
}

fn embedded_v4(seg: &[u16; 8]) -> Ipv4Addr {
    let [a, b] = seg[6].to_be_bytes();
    let [c, d] = seg[7].to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routable(s: &str) -> bool {
        is_globally_routable(s.parse().expect("test address parses"))
    }

    #[test]
    fn public_addresses_pass() {
        for addr in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(routable(addr), "{addr} should be routable");
        }
    }

    #[test]
    fn non_global_v4_denied() {
        for addr in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!routable(addr), "{addr} should be denied");
        }
    }

    #[test]
    fn non_global_v6_denied() {
        for addr in [
            "::",
            "::1",
            "::7f00:1",
            "64:ff9b:1::1",
            "100::1",
            "100:0:0:1::1",
            "3fff::1",
            "2001::1",
            "2001:db8::1",
            "5f00::1",
            "fc00::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!routable(addr), "{addr} should be denied");
        }
    }

    #[test]
    fn embedded_v4_judged_by_inner_address() {
        // IPv4-mapped loopback / private must not slip through.
        assert!(!routable("::ffff:127.0.0.1"));
        assert!(!routable("::ffff:192.168.0.1"));
        assert!(routable("::ffff:1.1.1.1"));
        // NAT64 and 6to4 wrapping a private address are denied.
        assert!(!routable("64:ff9b::a00:1")); // 10.0.0.1
        assert!(routable("64:ff9b::101:101")); // 1.1.1.1
        assert!(!routable("2002:7f00:1::1")); // 127.0.0.1
        assert!(routable("2002:101:101::1")); // 1.1.1.1
    }
}
