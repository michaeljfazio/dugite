//! Which addresses can be those of a peer on the public network, and when two
//! addresses are one.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `addr`, with an IPv4-mapped address (`::ffff:a.b.c.d`) as the IPv4 address it is.
/// cardano-node has these as two peers. No other form is taken for another.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr.ip().to_canonical() {
        ip @ IpAddr::V4(_) => SocketAddr::new(ip, addr.port()),
        // As it is: it may have a scope.
        IpAddr::V6(_) => addr,
    }
}

/// Returns true for IPs that should NEVER be accepted from P2P peer-sharing
/// or ledger-published relay records: loopback, unspecified (0.0.0.0/::),
/// link-local, private RFC1918 ranges, multicast, reserved IPv4, IPv6
/// unique-local (fc00::/7), discard-only and documentation ranges.
///
/// Such addresses on a public diffusion topology indicate either a
/// misconfigured operator or an adversarial attempt to redirect peers to
/// internal/intranet hosts. Static topology entries can still reference
/// them (e.g. a co-located BP+relay over 127.0.0.1) but they must never
/// be propagated as candidate peers.
///
/// Two kinds of address stay out on purpose. Teredo (`2001::/32`) and ISATAP
/// (`…:5efe:a.b.c.d`) carry an IPv4 address too, but we would not connect to it: the
/// first goes to a relay, the second to an ordinary IPv6 host. And 198.18.0.0/15
/// (benchmarking, RFC 2544) is accepted: test networks use it.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_ipv4(v4),
        IpAddr::V6(v6) => is_non_public_ipv6(v6),
    }
}

fn is_non_public_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        // 192.0.0.0/24 — IETF protocol assignments (RFC 6890)
        || ip.octets()[..3] == [192, 0, 0]
        // 100.64.0.0/10 — Carrier-grade NAT (RFC 6598)
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64)
        // 0.0.0.0/8 — "this network"
        || ip.octets()[0] == 0
        // 240.0.0.0/4 — reserved (RFC 1112), and broadcast
        || ip.octets()[0] >= 240
}

/// The IPv4 address an IPv6 address carries, for the forms that route to it:
/// IPv4-mapped `::ffff:a.b.c.d`, IPv4-translated (SIIT, RFC 2765)
/// `::ffff:0:a.b.c.d`, IPv4-compatible `::a.b.c.d` (deprecated; `::` and `::1`
/// are not), NAT64 `64:ff9b::/96` (RFC 6052, the low 32 bits) and 6to4
/// `2002::/16` (RFC 3056, segments 1 and 2). Without this,
/// `::ffff:127.0.0.1` or `2002:a9fe:a9fe::` passes the IPv6 checks while
/// reaching a loopback or link-local IPv4 host.
fn embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let v4 = |hi: u16, lo: u16| Ipv4Addr::from(((hi as u32) << 16) | lo as u32);
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return Some(mapped);
    }
    if s[..6] == [0, 0, 0, 0, 0xffff, 0] {
        return Some(v4(s[6], s[7]));
    }
    if s[..6] == [0; 6] && !ip.is_unspecified() && !ip.is_loopback() {
        return Some(v4(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return Some(v4(s[1], s[2]));
    }
    nat64_ipv4(ip)
}

/// The IPv4 host that a NAT64 address `64:ff9b::/96` stands for.
pub fn nat64_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let [prefix @ .., a, b, c, d] = ip.octets();
    (prefix == [0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0]).then(|| Ipv4Addr::new(a, b, c, d))
}

fn is_non_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = embedded_ipv4(ip) {
        return is_non_public_ipv4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fe80::/10 — link-local
        || (ip.segments()[0] & 0xffc0) == 0xfe80
        // fec0::/10 — site-local (deprecated by RFC 3879)
        || (ip.segments()[0] & 0xffc0) == 0xfec0
        // 100::/64 — discard-only (RFC 6666)
        || ip.segments()[..4] == [0x100, 0, 0, 0]
        // fc00::/7 — unique-local
        || (ip.segments()[0] & 0xfe00) == 0xfc00
        // 2001:db8::/32 — documentation
        || (ip.segments()[0] == 0x2001 && ip.segments()[1] == 0x0db8)
        // 3fff::/20 — documentation (RFC 9637)
        || (ip.segments()[0] == 0x3fff && ip.segments()[1] < 0x1000)
        // 64:ff9b:1::/48 — NAT64 local-use (RFC 8215): never routed
        // publicly, and where the IPv4 address sits depends on the site's
        // prefix length, so the whole prefix is refused
        || ip.segments()[..3] == [0x64, 0xff9b, 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first and the last address of each range, and their public neighbours.
    #[test]
    fn reserved_ranges_are_not_public_up_to_their_ends() {
        for ip in [
            "192.0.0.0",
            "192.0.0.255",
            "240.0.0.0",
            "255.255.255.254",
            "fec0::",
            "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "100::",
            "100::ffff:ffff:ffff:ffff",
            "3fff::",
            "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
            // In an address that carries an IPv4 one.
            "::ffff:240.0.0.1",
            "64:ff9b::192.0.0.1",
        ] {
            assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "191.255.255.255",
            "192.0.1.0",
            "223.255.255.255",
            "100:0:0:1::",
            "101::",
            "3ffe:ffff::1",
            "3fff:1000::",
            // Accepted on purpose.
            "198.18.0.1",
            "2001::a00:1",
            "2606:4700::5efe:a00:1",
        ] {
            assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn only_an_ipv4_mapped_address_has_another_form() {
        let of = |addr: &str| canonical(addr.parse().unwrap()).to_string();
        assert_eq!(of("[::ffff:1.2.3.4]:3001"), "1.2.3.4:3001");
        for addr in [
            "1.2.3.4:3001",
            "[fe80::1%4]:3001",
            "[64:ff9b::102:304]:3001",
            "[2002:102:304::1]:3001",
        ] {
            assert_eq!(of(addr), addr);
        }
    }
}
