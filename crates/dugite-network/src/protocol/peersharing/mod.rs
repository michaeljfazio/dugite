//! PeerSharing mini-protocol codec, client, server, and address filtering.
//!
//! Allows peers to exchange routable addresses for peer discovery.
//!
//! ## Wire format
//! - `MsgShareRequest` = `[0, amount]`
//! - `MsgSharePeers` = `[1, [*addr]]`
//! - `MsgDone` = `[2]`
//!
//! ## Address encoding
//! - IPv4: `[0, ipv4_u32, port_u16]`
//! - IPv6: `[1, w0_u32, w1_u32, w2_u32, w3_u32, port_u16]`
//! - No hostname variant (only used for DNS relays, not peer sharing).
//!
//! ## Address filtering
//! The server filters out non-routable addresses before sharing:
//! RFC1918 (10/8, 172.16/12, 192.168/16), CGNAT (100.64/10), loopback,
//! IPv6 ULA (fc00::/7), link-local (fe80::/10), IPv6 loopback (::1).

pub mod client;
pub mod server;

use minicbor::{data::Type, Decoder, Encoder};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// PeerSharing protocol messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerSharingMessage {
    /// Client requests up to `amount` peer addresses.
    MsgShareRequest(u8),
    /// Server replies with peer addresses.
    MsgSharePeers(Vec<SocketAddr>),
    /// Terminate the protocol.
    MsgDone,
}

// CBOR message tags
const TAG_SHARE_REQUEST: u64 = 0;
const TAG_SHARE_PEERS: u64 = 1;
const TAG_DONE: u64 = 2;

/// Upper bound on peer addresses per MsgSharePeers. The protocol's request
/// `amount` is u8, so a reply with more than 255 addresses is malformed —
/// reject early to prevent unbounded `Vec::reserve` from a hostile peer.
const MAX_SHARED_ADDRS: u64 = u8::MAX as u64;

/// Encode a PeerSharing message as CBOR.
pub fn encode_message(msg: &PeerSharingMessage) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    match msg {
        PeerSharingMessage::MsgShareRequest(amount) => {
            enc.array(2).expect("infallible");
            enc.u64(TAG_SHARE_REQUEST).expect("infallible");
            enc.u8(*amount).expect("infallible");
        }
        PeerSharingMessage::MsgSharePeers(addrs) => {
            enc.array(2).expect("infallible");
            enc.u64(TAG_SHARE_PEERS).expect("infallible");
            // As cardano-node's `encodeListWith`: only an empty list has a length.
            if addrs.is_empty() {
                enc.array(0).expect("infallible");
            } else {
                enc.begin_array().expect("infallible");
                for addr in addrs {
                    encode_address(&mut enc, addr);
                }
                enc.end().expect("infallible");
            }
        }
        PeerSharingMessage::MsgDone => {
            enc.array(1).expect("infallible");
            enc.u64(TAG_DONE).expect("infallible");
        }
    }
    buf
}

/// Decode a PeerSharing message from CBOR bytes.
pub fn decode_message(data: &[u8]) -> Result<PeerSharingMessage, String> {
    let mut dec = Decoder::new(data);
    let _arr_len = dec.array().map_err(|e| e.to_string())?;
    let tag = dec.u64().map_err(|e| e.to_string())?;

    match tag {
        TAG_SHARE_REQUEST => {
            let amount = dec.u8().map_err(|e| e.to_string())?;
            Ok(PeerSharingMessage::MsgShareRequest(amount))
        }
        TAG_SHARE_PEERS => {
            // Accept both definite and indefinite-length arrays.
            // The CDDL spec uses `[* addr]` which permits either encoding.
            let mut addrs = Vec::new();
            match dec.datatype().map_err(|e| e.to_string())? {
                Type::ArrayIndef => {
                    // B11: Cap indefinite-array items at MAX_SHARED_ADDRS.
                    // Without this a peer could stream thousands of addresses to
                    // cause memory pressure and repeated allocation spikes.
                    dec.array().map_err(|e| e.to_string())?;
                    let mut count: u64 = 0;
                    loop {
                        if dec.datatype().map_err(|e| e.to_string())? == Type::Break {
                            dec.skip().map_err(|e| e.to_string())?;
                            break;
                        }
                        if count >= MAX_SHARED_ADDRS {
                            return Err(format!(
                                "MsgSharePeers: indefinite array exceeded max \
                                 {MAX_SHARED_ADDRS} addresses"
                            ));
                        }
                        count += 1;
                        addrs.push(decode_address(&mut dec)?);
                    }
                }
                Type::Array => {
                    let len = dec
                        .array()
                        .map_err(|e| e.to_string())?
                        .ok_or("expected definite array length")?;
                    if len > MAX_SHARED_ADDRS {
                        return Err(format!(
                            "MsgSharePeers: array length {len} exceeds max {MAX_SHARED_ADDRS}"
                        ));
                    }
                    addrs.reserve(len as usize);
                    for _ in 0..len {
                        addrs.push(decode_address(&mut dec)?);
                    }
                }
                other => {
                    return Err(format!(
                        "MsgSharePeers: expected array of addresses, got {other:?}"
                    ));
                }
            }
            Ok(PeerSharingMessage::MsgSharePeers(addrs))
        }
        TAG_DONE => Ok(PeerSharingMessage::MsgDone),
        _ => Err(format!("unknown PeerSharing message tag: {tag}")),
    }
}

/// Encode a socket address as CBOR: `[0, ipv4, port]` or `[1, w0, w1, w2, w3, port]`.
///
/// `ipv4` is Haskell's `HostAddress` as it stands in memory
/// (`encodeRemoteAddress`, ouroboros-network 2.1.1.0 `PeerSharing/Codec.hs`
/// L29-43): the address in network byte order, read as a word of the host. The
/// peers run on little-endian machines, where the first octet is the lowest
/// byte: `1.2.3.4` = `0x04030201`. We write and read that order on every
/// platform, and not the order of our own host, because it is what the peers
/// use. The IPv6 words are plain numbers.
fn encode_address(enc: &mut Encoder<&mut Vec<u8>>, addr: &SocketAddr) {
    match addr.ip() {
        IpAddr::V4(ip) => {
            enc.array(3).expect("infallible");
            enc.u8(0).expect("infallible"); // IPv4 tag
            enc.u32(u32::from_le_bytes(ip.octets()))
                .expect("infallible");
            enc.u16(addr.port()).expect("infallible");
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            enc.array(6).expect("infallible");
            enc.u8(1).expect("infallible"); // IPv6 tag
                                            // Encode as 4 × u32 (pairs of 16-bit segments)
            enc.u32(((segments[0] as u32) << 16) | segments[1] as u32)
                .expect("infallible");
            enc.u32(((segments[2] as u32) << 16) | segments[3] as u32)
                .expect("infallible");
            enc.u32(((segments[4] as u32) << 16) | segments[5] as u32)
                .expect("infallible");
            enc.u32(((segments[6] as u32) << 16) | segments[7] as u32)
                .expect("infallible");
            enc.u16(addr.port()).expect("infallible");
        }
    }
}

/// Decode a socket address from CBOR.
fn decode_address(dec: &mut Decoder<'_>) -> Result<SocketAddr, String> {
    let _arr_len = dec.array().map_err(|e| e.to_string())?;
    let addr_type = dec.u8().map_err(|e| e.to_string())?;
    match addr_type {
        0 => {
            // IPv4: u32 + port
            let ip_u32 = dec.u32().map_err(|e| e.to_string())?;
            let port = dec.u16().map_err(|e| e.to_string())?;
            let ip = Ipv4Addr::from(ip_u32.to_le_bytes());
            Ok(SocketAddr::new(IpAddr::V4(ip), port))
        }
        1 => {
            // IPv6: 4 × u32 + port
            let w0 = dec.u32().map_err(|e| e.to_string())?;
            let w1 = dec.u32().map_err(|e| e.to_string())?;
            let w2 = dec.u32().map_err(|e| e.to_string())?;
            let w3 = dec.u32().map_err(|e| e.to_string())?;
            let port = dec.u16().map_err(|e| e.to_string())?;
            let ip = Ipv6Addr::new(
                (w0 >> 16) as u16,
                w0 as u16,
                (w1 >> 16) as u16,
                w1 as u16,
                (w2 >> 16) as u16,
                w2 as u16,
                (w3 >> 16) as u16,
                w3 as u16,
            );
            Ok(SocketAddr::new(IpAddr::V6(ip), port))
        }
        _ => Err(format!("unknown address type: {addr_type}")),
    }
}

/// Check if an IP address is routable (suitable for peer sharing).
///
/// Returns `false` for:
/// - RFC1918: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
/// - CGNAT: 100.64.0.0/10
/// - Loopback: 127.0.0.0/8
/// - Link-local: 169.254.0.0/16 (includes AWS/GCP/Azure metadata 169.254.169.254)
/// - Documentation ranges: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 (RFC 5737)
/// - Multicast: 224.0.0.0/4
/// - Reserved: 240.0.0.0/4, 255.255.255.255
/// - 0.0.0.0 (unspecified)
/// - IPv6 ULA: fc00::/7
/// - IPv6 link-local: fe80::/10
/// - IPv6 loopback: ::1
/// - IPv6 unspecified: ::
/// - IPv6 multicast: ff00::/8
///
/// B14: Mirrors cardano-node's `isRelayAddress` which excludes loopback, private,
/// link-local, and multicast for both IPv4 and IPv6.  The link-local exclusion is
/// critical because AWS/GCP/Azure metadata endpoints sit at 169.254.169.254.
pub fn is_routable(addr: &IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            // 10.0.0.0/8 (RFC1918)
            if octets[0] == 10 {
                return false;
            }
            // 172.16.0.0/12 (RFC1918)
            if octets[0] == 172 && (octets[1] & 0xF0) == 16 {
                return false;
            }
            // 192.168.0.0/16 (RFC1918)
            if octets[0] == 192 && octets[1] == 168 {
                return false;
            }
            // 100.64.0.0/10 (CGNAT, RFC6598)
            if octets[0] == 100 && (octets[1] & 0xC0) == 64 {
                return false;
            }
            // 127.0.0.0/8 (loopback)
            if octets[0] == 127 {
                return false;
            }
            // 169.254.0.0/16 (link-local; includes cloud metadata 169.254.169.254)
            if octets[0] == 169 && octets[1] == 254 {
                return false;
            }
            // 192.0.2.0/24 (TEST-NET-1, RFC5737)
            if octets[0] == 192 && octets[1] == 0 && octets[2] == 2 {
                return false;
            }
            // 198.51.100.0/24 (TEST-NET-2, RFC5737)
            if octets[0] == 198 && octets[1] == 51 && octets[2] == 100 {
                return false;
            }
            // 203.0.113.0/24 (TEST-NET-3, RFC5737)
            if octets[0] == 203 && octets[1] == 0 && octets[2] == 113 {
                return false;
            }
            // 224.0.0.0/4 (multicast)
            if octets[0] >= 224 && octets[0] <= 239 {
                return false;
            }
            // 240.0.0.0/4 (reserved) and 255.255.255.255 (broadcast)
            if octets[0] >= 240 {
                return false;
            }
            // 0.0.0.0 (unspecified)
            if ip.is_unspecified() {
                return false;
            }
            true
        }
        IpAddr::V6(ip) => {
            // ::1 (loopback)
            if ip.is_loopback() {
                return false;
            }
            // :: (unspecified)
            if ip.is_unspecified() {
                return false;
            }
            let segments = ip.segments();
            // fc00::/7 (ULA)
            if (segments[0] & 0xFE00) == 0xFC00 {
                return false;
            }
            // fe80::/10 (link-local)
            if (segments[0] & 0xFFC0) == 0xFE80 {
                return false;
            }
            // ff00::/8 (multicast)
            if (segments[0] & 0xFF00) == 0xFF00 {
                return false;
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_share_request_roundtrip() {
        let msg = PeerSharingMessage::MsgShareRequest(5);
        let encoded = encode_message(&msg);
        let decoded = decode_message(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn msg_share_peers_ipv4_roundtrip() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 3001);
        let msg = PeerSharingMessage::MsgSharePeers(vec![addr]);
        let encoded = encode_message(&msg);
        let decoded = decode_message(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn msg_share_peers_ipv6_roundtrip() {
        let addr = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
            3001,
        );
        let msg = PeerSharingMessage::MsgSharePeers(vec![addr]);
        let encoded = encode_message(&msg);
        let decoded = decode_message(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    /// `1.2.3.4:3001` and `[2001:db8::1]:3001`, encoded by hand after
    /// ouroboros-network 2.1.1.0. No bytes of a running cardano-node were
    /// compared.
    ///
    /// The list has no length (`encodeListWith`, `Protocol/PeerSharing/Codec.hs`
    /// L81-84). An IPv4 address is the raw `HostAddress` word, whose first octet
    /// is the lowest byte on a little-endian host; the IPv6 words are the same
    /// on every host (`encodeRemoteAddress`, `PeerSelection/PeerSharing/Codec.hs`
    /// L29-43).
    #[test]
    fn msg_share_peers_is_encoded_as_by_cardano_node() {
        #[rustfmt::skip]
        let wire = [
            0x82, 0x01, 0x9f,
            0x83, 0x00, 0x1a, 0x04, 0x03, 0x02, 0x01, 0x19, 0x0b, 0xb9,
            0x86, 0x01, 0x1a, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x00, 0x01, 0x19, 0x0b, 0xb9,
            0xff,
        ];
        let msg = PeerSharingMessage::MsgSharePeers(vec![
            "1.2.3.4:3001".parse().unwrap(),
            "[2001:db8::1]:3001".parse().unwrap(),
        ]);
        assert_eq!(decode_message(&wire).unwrap(), msg);
        assert_eq!(encode_message(&msg), wire);
    }

    /// Only an empty list has a length (`encodeListWith _ [] = encodeListLen 0`).
    #[test]
    fn an_empty_msg_share_peers_is_encoded_as_by_cardano_node() {
        let msg = PeerSharingMessage::MsgSharePeers(vec![]);
        assert_eq!(encode_message(&msg), [0x82, 0x01, 0x80]);
        assert_eq!(decode_message(&[0x82, 0x01, 0x80]).unwrap(), msg);
    }

    /// `127.0.0.1` from cardano-node is the word `0x0100007f`. Read the other
    /// way round it is `1.0.0.127`, which the address filter lets through.
    #[test]
    fn a_loopback_address_from_cardano_node_is_not_routable() {
        let wire = [
            0x82, 0x01, 0x81, 0x83, 0x00, 0x1a, 0x01, 0x00, 0x00, 0x7f, 0x19, 0x0b, 0xb9,
        ];
        let PeerSharingMessage::MsgSharePeers(peers) = decode_message(&wire).unwrap() else {
            panic!("not MsgSharePeers");
        };
        assert_eq!(peers, ["127.0.0.1:3001".parse().unwrap()]);
        assert!(!is_routable(&peers[0].ip()));
    }

    #[test]
    fn msg_done_roundtrip() {
        let encoded = encode_message(&PeerSharingMessage::MsgDone);
        let decoded = decode_message(&encoded).unwrap();
        assert_eq!(decoded, PeerSharingMessage::MsgDone);
    }

    // ─── Address filtering tests ───

    #[test]
    fn routable_public_ipv4() {
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))));
    }

    #[test]
    fn non_routable_rfc1918_10() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(10, 255, 255, 255))));
    }

    #[test]
    fn non_routable_rfc1918_172() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255))));
        // 172.32.0.0 is routable
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(172, 32, 0, 1))));
    }

    #[test]
    fn non_routable_rfc1918_192() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(192, 168, 255, 255))));
    }

    #[test]
    fn non_routable_cgnat() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(100, 127, 255, 255))));
        // 100.128.0.0 is routable
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    }

    #[test]
    fn non_routable_loopback() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    #[test]
    fn non_routable_unspecified() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
    }

    #[test]
    fn non_routable_ipv6_ula() {
        // fc00::/7 — ULA addresses
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFC00, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFD00, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn non_routable_ipv6_link_local() {
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFE80, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn non_routable_ipv6_loopback() {
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn routable_public_ipv6() {
        assert!(is_routable(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x0db8, 0, 0, 0, 0, 0, 1
        ))));
    }

    // ─── B14 new ranges ───

    /// B14: RFC 5737 documentation ranges must be rejected (TEST-NET-1/2/3).
    #[test]
    fn non_routable_rfc5737_doc_ranges() {
        // TEST-NET-1: 192.0.2.0/24
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(192, 0, 2, 255))));
        // Adjacent /24 should be routable (not in 192.0.2.x).
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(192, 0, 3, 1))));

        // TEST-NET-2: 198.51.100.0/24
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(198, 51, 100, 0))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(198, 51, 100, 200))));
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(198, 51, 99, 1))));

        // TEST-NET-3: 203.0.113.0/24
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(203, 0, 113, 254))));
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(203, 0, 114, 1))));
    }

    /// B14: IPv4 multicast (224.0.0.0/4) must be rejected.
    #[test]
    fn non_routable_ipv4_multicast() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(239, 255, 255, 255))));
        // 223.x.x.x is just below the multicast boundary — routable.
        assert!(is_routable(&IpAddr::V4(Ipv4Addr::new(223, 0, 0, 1))));
    }

    /// B14: IPv4 reserved range (240.0.0.0/4) and broadcast must be rejected.
    #[test]
    fn non_routable_ipv4_reserved_and_broadcast() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255))));
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(248, 0, 0, 1))));
    }

    /// B14: IPv6 multicast (ff00::/8) must be rejected.
    #[test]
    fn non_routable_ipv6_multicast() {
        // ff02::1 (all nodes) and ff0e::1 (global scope multicast)
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFF02, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFF0E, 0, 0, 0, 0, 0, 0, 1
        ))));
        // 0xFE00 is NOT multicast (fe00::/9 is below ff00::/8).
        assert!(!is_routable(&IpAddr::V6(Ipv6Addr::new(
            0xFE80, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    /// B14: Cloud metadata endpoint 169.254.169.254 must be blocked (SSRF prevention).
    #[test]
    fn non_routable_cloud_metadata_endpoint() {
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        // Any 169.254.x.x is link-local.
        assert!(!is_routable(&IpAddr::V4(Ipv4Addr::new(169, 254, 0, 1))));
    }

    /// B11: MsgSharePeers indefinite-length array beyond MAX_SHARED_ADDRS is rejected.
    #[test]
    fn msg_share_peers_indefinite_over_cap_rejected() {
        // Build an indefinite-length MsgSharePeers with MAX_SHARED_ADDRS+1 entries.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(1).unwrap(); // TAG_SHARE_PEERS
        enc.begin_array().unwrap(); // indefinite-length
        for i in 0..=(MAX_SHARED_ADDRS as u8) {
            // Each entry is a valid IPv4 address struct: [0, ip_u32, port_u16]
            enc.array(3).unwrap();
            enc.u8(0).unwrap();
            enc.u32(u32::from(Ipv4Addr::new(1, 2, 3, i.wrapping_add(1))))
                .unwrap();
            enc.u16(3001).unwrap();
        }
        enc.end().unwrap(); // break
        let result = decode_message(&buf);
        assert!(
            result.is_err(),
            "over-cap indefinite array must be rejected"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("exceeded max"),
            "error must mention cap: {err}"
        );
    }

    /// B11: MsgSharePeers definite-length array beyond MAX_SHARED_ADDRS is rejected.
    #[test]
    fn msg_share_peers_definite_over_cap_rejected() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(1).unwrap(); // TAG_SHARE_PEERS
                             // definite array of MAX_SHARED_ADDRS+1 entries
        enc.array(MAX_SHARED_ADDRS + 1).unwrap();
        // No actual elements needed — the length check fires before reading items.
        let result = decode_message(&buf);
        assert!(result.is_err(), "over-cap definite array must be rejected");
    }
}
