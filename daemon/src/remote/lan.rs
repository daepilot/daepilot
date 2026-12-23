//! This computer's own addresses in private networks: at home, in an office, in a café.

use super::tailscale;
use std::net::{IpAddr, UdpSocket};

/// Whether it's a private address (RFC 1918, fc00::/7). Tailscale's own are a way in of their own.
pub fn in_range(ip: IpAddr) -> bool {
    !tailscale::in_range(ip)
        && match ip.to_canonical() {
            IpAddr::V4(ip) => ip.is_private(),
            IpAddr::V6(ip) => ip.is_unique_local(),
        }
}

/// The address this computer would call from. Nothing is sent: connecting a UDP socket only looks up the way.
fn usual() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// The usual one first: others may be of networks only this computer is in (virtual machines, containers), and where
/// that shows they are left out, unless this is such a machine itself. Other VPNs' are left out too: the person says
/// yes to the network around them.
fn pick(all: Vec<tailscale::Interface>, usual: Option<IpAddr>) -> Vec<IpAddr> {
    let own = |i: &tailscale::Interface| usual.is_some_and(|u| i.ips.contains(&u));
    let real = all.into_iter().filter(|i| !i.tunnel && (i.card || own(i)));
    let mut ips: Vec<IpAddr> = real
        .flat_map(|i| i.ips)
        .filter(|ip| in_range(*ip))
        .collect();
    ips.sort_by_key(|ip| (Some(*ip) != usual, ip.is_ipv6()));
    ips
}

/// This computer's private addresses now.
pub fn addresses() -> Vec<IpAddr> {
    pick(tailscale::interfaces(), usual())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ip: &str) -> IpAddr {
        ip.parse().unwrap()
    }

    #[test]
    fn private_and_nothing_else() {
        for yes in [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "::ffff:192.168.1.1",
            "fd00::1",
            "fc00::1",
        ] {
            assert!(in_range(at(yes)), "{yes}");
        }
        for no in [
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "::1",
            "8.8.8.8",
            "172.32.0.1",
            "169.254.1.1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:8.8.8.8",
            "100.64.0.1",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(!in_range(at(no)), "{no}");
        }
    }

    #[test]
    fn the_usual_one_first_and_no_tunnels() {
        let on = |tunnel, card, ips: &[&str]| tailscale::Interface {
            name: "x".into(),
            tunnel,
            card,
            ips: ips.iter().map(|i| at(i)).collect(),
        };
        let all = vec![
            on(false, true, &["fd00::2", "172.28.0.1", "fe80::1"]),
            on(false, true, &["192.168.0.5", "8.8.8.8"]),
            on(true, true, &["10.8.0.2"]),
            on(false, false, &["172.17.0.1"]),
        ];
        assert_eq!(
            pick(all, Some(at("192.168.0.5"))),
            [at("192.168.0.5"), at("172.28.0.1"), at("fd00::2")]
        );
        // in a container
        let all = vec![on(false, false, &["172.17.0.2"])];
        assert_eq!(pick(all, Some(at("172.17.0.2"))), [at("172.17.0.2")]);
        assert!(addresses().into_iter().all(in_range));
    }
}
