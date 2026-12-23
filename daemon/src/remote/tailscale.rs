//! This computer's own Tailscale addresses.
//!
//! An address in 100.64.0.0/10 proves nothing: carriers give them out too (a phone's hotspot, some home routers), and
//! any router can hand out one in fd7a:115c:a1e0::/48. So the interface that has it must be Tailscale's as well:
//! - Windows: a virtual adapter named "Tailscale", the name Tailscale's own code looks for.
//! - Linux: a point-to-point interface (a tunnel) named "tailscale…", likewise. One renamed with `--tun` isn't found.
//! - macOS: every VPN is a "utun…", so it must also have an address in Tailscale's own IPv6 range.
//!
//! How sure is that? A carrier, a router or another VPN with its usual settings doesn't pass. An administrator of this
//! computer can make an interface that does, and on macOS another VPN set up with Tailscale's IPv6 range would.
//! Tailscale itself isn't asked.

use std::net::{IpAddr, Ipv6Addr};

/// Whether Tailscale gives out such an address. ChromeOS uses 100.115.92.0/23 inside; Tailscale leaves it alone.
pub fn in_range(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            a == 100 && b & 0xc0 == 64 && !(b == 115 && c & 0xfe == 92)
        }
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// A network interface that is up.
#[derive(Debug, Default)]
pub struct Interface {
    pub name: String,
    /// virtual (Windows) or point-to-point (elsewhere): not a network card
    pub tunnel: bool,
    /// Linux and macOS: a network card, or made of one (a bridge, a VLAN), so other computers may be behind it. Not
    /// what containers and virtual machines have on this computer only, nor loopback. Windows: not told, always true.
    pub card: bool,
    pub ips: Vec<IpAddr>,
}

/// A card has a device; what is made of others names them.
#[cfg(target_os = "linux")]
fn is_card(name: &str) -> bool {
    let at = std::path::Path::new("/sys/class/net").join(name);
    at.join("device").exists()
        || std::fs::read_dir(at)
            .into_iter()
            .flatten()
            .flatten()
            .any(|f| {
                let f = f.file_name();
                f.to_str()
                    .and_then(|f| f.strip_prefix("lower_"))
                    .is_some_and(is_card)
            })
}

/// Ethernet and Wi-Fi are "en…"; "bridge100", "vmnet1", "vnic0" are of virtual machines.
#[cfg(all(unix, not(target_os = "linux")))]
fn is_card(name: &str) -> bool {
    name.starts_with("en")
}

fn is_tailscale(os: &str, i: &Interface) -> bool {
    let own_range = |ip: &IpAddr| matches!(ip, IpAddr::V6(_)) && in_range(*ip);
    i.tunnel
        && match os {
            "windows" => i.name == "Tailscale",
            "macos" => i.name.starts_with("utun") && i.ips.iter().any(own_range),
            _ => i.name.starts_with("tailscale"),
        }
}

fn pick(os: &str, all: Vec<Interface>) -> Vec<IpAddr> {
    let ours = all.into_iter().filter(|i| is_tailscale(os, i));
    ours.flat_map(|i| i.ips)
        .filter(|ip| in_range(*ip))
        .collect()
}

/// This computer's Tailscale addresses now. Can't be asked: none.
pub fn addresses() -> Vec<IpAddr> {
    pick(std::env::consts::OS, interfaces())
}

/// From an address as the system gives it. None: another kind.
///
/// # Safety
/// `at` is null or points at a socket address as long as its family says.
unsafe fn ip(at: *const SockAddr) -> Option<IpAddr> {
    if at.is_null() {
        return None;
    }
    // SAFETY: as above
    unsafe {
        match i32::from((*at).sa_family) {
            f if f == i32::from(AF_INET) => {
                // in network order: the bytes are the address as it is written
                let bytes: [u8; 4] = std::mem::transmute((*at.cast::<SockAddr4>()).sin_addr);
                Some(bytes.into())
            }
            f if f == i32::from(AF_INET6) => {
                let bytes: [u8; 16] = std::mem::transmute((*at.cast::<SockAddr6>()).sin6_addr);
                Some(Ipv6Addr::from(bytes).into())
            }
            _ => None,
        }
    }
}

#[cfg(unix)]
use libc::{sockaddr as SockAddr, sockaddr_in as SockAddr4, sockaddr_in6 as SockAddr6};
#[cfg(unix)]
const AF_INET: u8 = libc::AF_INET as u8;
#[cfg(unix)]
const AF_INET6: u8 = libc::AF_INET6 as u8;
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, SOCKADDR as SockAddr, SOCKADDR_IN as SockAddr4, SOCKADDR_IN6 as SockAddr6,
};

#[cfg(unix)]
pub fn interfaces() -> Vec<Interface> {
    let mut all: Vec<Interface> = vec![];
    // SAFETY: the list is read only between getifaddrs and freeifaddrs
    unsafe {
        let mut first = std::ptr::null_mut();
        if libc::getifaddrs(&mut first) != 0 {
            return all;
        }
        let mut next = first;
        while let Some(a) = next.as_ref() {
            next = a.ifa_next;
            let flags = a.ifa_flags as libc::c_int;
            let Some(ip) = ip(a.ifa_addr).filter(|_| flags & libc::IFF_UP != 0) else {
                continue;
            };
            let name = std::ffi::CStr::from_ptr(a.ifa_name)
                .to_string_lossy()
                .into_owned();
            let tunnel = flags & libc::IFF_POINTOPOINT != 0;
            match all.iter_mut().find(|i| i.name == name) {
                Some(i) => i.ips.push(ip),
                None => all.push(Interface {
                    card: is_card(&name),
                    name,
                    tunnel,
                    ips: vec![ip],
                }),
            }
        }
        libc::freeifaddrs(first);
    }
    all
}

#[cfg(windows)]
pub fn interfaces() -> Vec<Interface> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    // what is there may grow between two calls
    for _ in 0..4 {
        // u64: aligned as the list needs it
        let mut room = vec![0u64; size as usize / 8 + 1];
        let list = room.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `room` is at least `size` bytes, and the list in it is read while it lives
        unsafe {
            match GetAdaptersAddresses(AF_UNSPEC.into(), flags, std::ptr::null(), list, &mut size) {
                ERROR_SUCCESS => {}
                ERROR_BUFFER_OVERFLOW => continue,
                _ => return vec![],
            }
            let mut all = vec![];
            let mut next = list.cast_const();
            while let Some(a) = next.as_ref() {
                next = a.Next;
                if a.OperStatus != IfOperStatusUp {
                    continue;
                }
                let mut ips = vec![];
                let mut unicast = a.FirstUnicastAddress.cast_const();
                while let Some(u) = unicast.as_ref() {
                    unicast = u.Next;
                    ips.extend(ip(u.Address.lpSockaddr));
                }
                let len = (0..).take_while(|i| *a.FriendlyName.add(*i) != 0).count();
                let name =
                    String::from_utf16_lossy(std::slice::from_raw_parts(a.FriendlyName, len));
                all.push(Interface {
                    name,
                    tunnel: a.IfType == IF_TYPE_PROP_VIRTUAL,
                    card: true,
                    ips,
                });
            }
            return all;
        }
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ip: &str) -> IpAddr {
        ip.parse().unwrap()
    }

    #[test]
    fn the_range_ends_where_it_ends() {
        for yes in [
            "100.64.0.0",
            "100.100.1.2",
            "100.127.255.255",
            "::ffff:100.64.0.1",
            "fd7a:115c:a1e0::1",
            "100.115.91.1",
            "100.115.94.1",
        ] {
            assert!(in_range(at(yes)), "{yes}");
        }
        for no in [
            "100.63.255.255",
            "100.128.0.0",
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "::1",
            "192.168.0.1",
            "fd7a:115c:a1e1::1",
            "100.115.92.1",
            "100.115.93.1",
        ] {
            assert!(!in_range(at(no)), "{no}");
        }
    }

    #[test]
    fn a_carriers_address_is_not_tailscales() {
        let on = |os, name: &str, tunnel, ips: &[&str]| {
            pick(
                os,
                vec![Interface {
                    name: name.into(),
                    tunnel,
                    card: true,
                    ips: ips.iter().map(|i| at(i)).collect(),
                }],
            )
            .len()
        };
        let (v4, v6) = ("100.100.1.2", "fd7a:115c:a1e0::1");
        // its other addresses (link-local) are left out
        assert_eq!(
            on(
                "windows",
                "Tailscale",
                true,
                &[v4, v6, "fe80::1", "169.254.1.1"]
            ),
            2
        );
        assert_eq!(on("linux", "tailscale0", true, &[v4]), 1);
        assert_eq!(on("macos", "utun4", true, &[v4, v6]), 2);
        // carriers, a rogue router, other VPNs, a card that only has the name
        for (os, name, tunnel) in [
            ("windows", "Cellular", false),
            ("windows", "Ethernet", false),
            ("windows", "Tailscale", false),
            ("windows", "CloudflareWARP", true),
            ("linux", "wwan0", true),
            ("linux", "eth0", false),
            ("linux", "tailscale0", false),
            ("macos", "en0", false),
            ("macos", "pdp_ip0", true),
        ] {
            assert_eq!(on(os, name, tunnel, &[v4, v6]), 0, "{os} {name}");
        }
        assert_eq!(on("macos", "utun4", true, &[v4]), 0);
    }

    #[test]
    fn this_computers_interfaces_can_be_read() {
        let all = interfaces();
        assert!(
            all.iter()
                .any(|i| !i.name.is_empty() && i.ips.contains(&at("127.0.0.1"))),
            "{all:?}"
        );
        assert!(addresses().into_iter().all(in_range));
    }
}
