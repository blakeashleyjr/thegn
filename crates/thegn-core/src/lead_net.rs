//! Pure network admission policy for the Lead's host-side HTTP proxy.

use std::net::IpAddr;

/// Why a proxy destination was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Port zero cannot be a useful remote destination.
    PortZero,
    /// The name resolved to no addresses.
    NoAddresses,
    /// At least one resolved address is not globally routable.
    NonPublicAddress,
}

/// The outcome of checking one proxy destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The destination is eligible for a host-side connection.
    Allow,
    /// The destination must not be connected to.
    Refuse(Refusal),
}

/// Refuse loopback, unspecified (all of 0.0.0.0/8), link-local, private,
/// unique-local, site-local and carrier-grade NAT destinations, including an
/// IPv4 one embedded in an IPv4-mapped, IPv4-compatible, NAT64 (64:ff9b::/96)
/// or 6to4 (2002::/16) IPv6 address. The local-use NAT64 prefix
/// (64:ff9b:1::/48), whose IPv4 position depends on the deployment's prefix
/// length, and Teredo (2001::/32), which tunnels to an arbitrary IPv4
/// address, are refused outright. Every resolved address must pass, so a
/// mixed public/private DNS answer cannot bypass the boundary. This explicit
/// denylist does not prove that an allowed address is globally routable.
pub fn decide(_host: &str, resolved_addrs: &[IpAddr], port: u16) -> Decision {
    if port == 0 {
        return Decision::Refuse(Refusal::PortZero);
    }
    if resolved_addrs.is_empty() {
        return Decision::Refuse(Refusal::NoAddresses);
    }
    if resolved_addrs.iter().any(|addr| !is_public(*addr)) {
        return Decision::Refuse(Refusal::NonPublicAddress);
    }
    Decision::Allow
}

fn is_public(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !(ip.is_loopback()
                || a == 0
                || ip.is_link_local()
                || ip.is_private()
                || (a == 100 && (64..=127).contains(&b)))
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_public(IpAddr::V4(mapped));
            }
            let segments = ip.segments();
            // The local-use NAT64 prefix (64:ff9b:1::/48, RFC 8215) may embed
            // its IPv4 address at any RFC 6052 prefix length, and a Teredo
            // address (2001::/32) reaches an IPv4 address of its own choosing
            // through a relay: neither can be judged, so neither is allowed.
            if segments[..3] == [0x64, 0xff9b, 1] || segments[..2] == [0x2001, 0] {
                return false;
            }
            // A 6to4 address (2002::/16, RFC 3056) is routed to the IPv4
            // address in its second and third segments.
            if segments[0] == 0x2002 {
                let [a, b] = segments[1].to_be_bytes();
                let [c, d] = segments[2].to_be_bytes();
                return is_public(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            }
            // An IPv4 address embedded in the NAT64 well-known prefix
            // (64:ff9b::/96, RFC 6052) or the deprecated IPv4-compatible
            // form (::/96) is judged as that IPv4 address: on a NAT64 or
            // tunnelled host `64:ff9b::10.0.0.1` reaches 10.0.0.1.
            let embeds_v4 = segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
                || (segments[..6] == [0; 6] && !ip.is_loopback() && !ip.is_unspecified());
            if embeds_v4 {
                let [.., a, b, c, d] = ip.octets();
                return is_public(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            }
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || (segments[0] & 0xffc0 == 0xfe80)
                // Deprecated site-local (fec0::/10, RFC 3879), still routed
                // as private space on networks that kept it.
                || (segments[0] & 0xffc0 == 0xfec0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn refuses_non_public_addresses_and_zero_port() {
        for addr in [
            "127.0.0.1",
            "::1",
            "0.0.0.0",
            "169.254.2.3",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.2",
            "100.64.0.1",
            "100.127.255.254",
            "fc00::1",
            "fdff::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert_eq!(
                decide("example.test", &[ip(addr)], 443),
                Decision::Refuse(Refusal::NonPublicAddress),
                "{addr}"
            );
        }
        assert_eq!(
            decide("example.test", &[ip("8.8.8.8")], 0),
            Decision::Refuse(Refusal::PortZero)
        );
        assert_eq!(
            decide("example.test", &[], 443),
            Decision::Refuse(Refusal::NoAddresses)
        );
    }

    #[test]
    fn refuses_private_ipv4_embedded_in_ipv6_and_this_network() {
        for addr in [
            // NAT64 well-known prefix carrying a non-public IPv4 address.
            "64:ff9b::10.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::192.168.1.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::100.64.0.1",
            // Deprecated IPv4-compatible form.
            "::10.0.0.1",
            "::127.0.0.1",
            "::169.254.169.254",
            // 0.0.0.0/8, not just 0.0.0.0.
            "0.1.2.3",
            "::ffff:0.0.0.1",
        ] {
            assert_eq!(
                decide("example.test", &[ip(addr)], 443),
                Decision::Refuse(Refusal::NonPublicAddress),
                "{addr}"
            );
        }
        // A public IPv4 address behind NAT64 is still allowed.
        assert_eq!(
            decide("example.test", &[ip("64:ff9b::8.8.8.8")], 443),
            Decision::Allow
        );
    }

    #[test]
    fn refuses_tunnel_and_local_use_translation_prefixes() {
        for addr in [
            // Local-use NAT64 (RFC 8215): /96 and /64 embeddings of 10.0.0.1,
            // and a public-looking one, all refused.
            "64:ff9b:1::10.0.0.1",
            "64:ff9b:1:0:a:0:100:0",
            "64:ff9b:1::8.8.8.8",
            // Teredo, whose client half is an obfuscated arbitrary IPv4.
            "2001:0:4136:e378:8000:63bf:f5ff:fffe",
            "2001::1",
            // 6to4 carrying a non-public IPv4 address.
            "2002:a00:1::1",
            "2002:7f00:1::",
            "2002:c0a8:101::1",
            "2002:a9fe:a9fe::1",
            "2002:6440:1::1",
            // Deprecated site-local.
            "fec0::1",
            "feff:ffff::1",
        ] {
            assert_eq!(
                decide("example.test", &[ip(addr)], 443),
                Decision::Refuse(Refusal::NonPublicAddress),
                "{addr}"
            );
        }
        // 6to4 carrying a public IPv4 address is judged as that address.
        assert_eq!(
            decide("example.test", &[ip("2002:808:808::1")], 443),
            Decision::Allow
        );
        // Neighbours of the refused prefixes stay allowed.
        for addr in ["64:ff9b:2::1", "2001:4860:4860::8888", "2003::1"] {
            assert_eq!(
                decide("example.test", &[ip(addr)], 443),
                Decision::Allow,
                "{addr}"
            );
        }
    }

    #[test]
    fn allows_public_address_and_refuses_mixed_answers() {
        assert_eq!(
            decide(
                "example.test",
                &[IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))],
                443
            ),
            Decision::Allow
        );
        assert_eq!(
            decide("example.test", &[ip("8.8.8.8"), ip("10.0.0.1")], 443),
            Decision::Refuse(Refusal::NonPublicAddress)
        );
        assert_eq!(
            decide(
                "example.test",
                &[IpAddr::V6(Ipv6Addr::from(
                    0x2606_4700_4700_0000_0000_0000_0000_1111u128
                ))],
                443
            ),
            Decision::Allow
        );
    }
}
