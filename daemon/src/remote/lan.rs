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

/// The addresses this computer calls from now, one for IPv4 and one for IPv6. Nothing is sent: connecting a UDP socket
/// only looks up the way.
pub fn outgoing() -> Vec<IpAddr> {
    let ways = [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")];
    let from = |(any, to)| {
        let s = UdpSocket::bind(any).ok()?;
        s.connect(to).ok()?;
        s.local_addr().ok().map(|a| a.ip())
    };
    ways.into_iter().filter_map(from).collect()
}

/// Addresses other computers of a network reach this one at, the usual one first. Those of network cards; others are
/// of networks that are only on this computer (virtual machines, containers) or somewhere else (VPNs), and the person
/// says yes to the network around them.
///
/// But a bridge, a team or a virtual switch (Hyper-V's external one) takes a card over: the card has no address any
/// more, and what took it has the real one. So when some card that is up has none, or there is no card at all as in a
/// container, one that isn't a card counts too if it leads elsewhere: it has a gateway, or the usual address.
fn pick(all: Vec<tailscale::Interface>, usual: Option<IpAddr>) -> Vec<IpAddr> {
    let mut cards = all.iter().filter(|i| i.card).peekable();
    let taken = cards.peek().is_none() || cards.any(|i| i.ips.is_empty());
    let leads = |i: &tailscale::Interface| i.gateway || usual.is_some_and(|u| i.ips.contains(&u));
    let real = all
        .into_iter()
        .filter(|i| !i.tunnel && (i.card || taken && leads(i)));
    let mut ips: Vec<IpAddr> = real
        .flat_map(|i| i.ips)
        .filter(|ip| in_range(*ip))
        .collect();
    ips.sort_by_key(|ip| (Some(*ip) != usual, ip.is_ipv6()));
    ips
}

/// This computer's private addresses now.
pub fn addresses() -> Vec<IpAddr> {
    pick(tailscale::interfaces(), outgoing().first().copied())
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

    fn on(name: &str, ips: &[&str]) -> tailscale::Interface {
        tailscale::Interface {
            name: name.into(),
            ips: ips.iter().map(|i| at(i)).collect(),
            ..Default::default()
        }
    }

    fn card(name: &str, ips: &[&str]) -> tailscale::Interface {
        tailscale::Interface {
            card: true,
            gateway: !ips.is_empty(),
            ..on(name, ips)
        }
    }

    fn with_gateway(name: &str, ips: &[&str]) -> tailscale::Interface {
        tailscale::Interface {
            gateway: true,
            ..on(name, ips)
        }
    }

    #[test]
    fn the_usual_one_first_and_no_tunnels() {
        let vpn = tailscale::Interface {
            tunnel: true,
            ..with_gateway("wg0", &["10.8.0.2"])
        };
        let all = vec![
            card("eth1", &["fd00::2", "172.28.0.1", "fe80::1"]),
            card("eth0", &["192.168.0.5", "8.8.8.8"]),
            vpn,
            on("docker0", &["172.17.0.1"]),
        ];
        assert_eq!(
            pick(all, Some(at("192.168.0.5"))),
            [at("192.168.0.5"), at("172.28.0.1"), at("fd00::2")]
        );
        // in a container
        let all = vec![on("eth0", &["172.17.0.2"]), on("br", &["172.18.0.1"])];
        assert_eq!(pick(all, Some(at("172.17.0.2"))), [at("172.17.0.2")]);
        assert!(addresses().into_iter().all(in_range));
    }

    /// As Windows tells of them.
    #[test]
    fn only_adapters_other_computers_are_behind() {
        let only_here = || {
            vec![
                on("vEthernet (WSL (Hyper-V firewall))", &["172.19.240.1"]),
                on("vEthernet (Default Switch)", &["172.20.0.1"]),
                on("VirtualBox Host-Only Network", &["192.168.56.1"]),
                on("VMware Network Adapter VMnet8", &["192.168.17.1"]),
                on("Loopback Pseudo-Interface 1", &["127.0.0.1", "::1"]),
            ]
        };
        let picked = |more: Vec<tailscale::Interface>, usual: &str| {
            let all = only_here().into_iter().chain(more).collect();
            pick(all, Some(at(usual)))
        };
        let wifi = || card("Wi-Fi", &["172.30.1.35", "fe80::1"]);
        assert_eq!(picked(vec![wifi()], "172.30.1.35"), [at("172.30.1.35")]);
        // an Ethernet VPN (tap) that all traffic goes through
        let tap = || with_gateway("OpenVPN TAP-Windows6", &["10.8.0.6"]);
        assert_eq!(picked(vec![wifi(), tap()], "10.8.0.6"), [at("172.30.1.35")]);

        // Hyper-V's external switch has the card, and its adapter the card's address
        let switch = || with_gateway("vEthernet (External)", &["192.168.0.5"]);
        let card_of_it = || card("Ethernet", &[]);
        let one = picked(vec![card_of_it(), switch()], "192.168.0.5");
        assert_eq!(one, [at("192.168.0.5")]);
        let both = picked(vec![wifi(), card_of_it(), switch()], "172.30.1.35");
        assert_eq!(both, [at("172.30.1.35"), at("192.168.0.5")]);
        // no network at all
        assert_eq!(pick(only_here(), None), [] as [IpAddr; 0]);
    }
}
