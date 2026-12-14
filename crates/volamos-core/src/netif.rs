//! The network interfaces a guest's `bsdsocket.library` sees, for the calls
//! that ask about them: `In_LocalAddr()`, `ObtainInterfaceList()` and
//! `QueryInterfaceTagList()`.
//!
//! What the guest sees depends on [`crate::bsdsocket::NetAccess`]. With the
//! host's network, its interfaces are the host's, read through
//! `getifaddrs(3)`: a program that asks "what is my address?" gets a true
//! answer, and the hardware address is the machine's own where the host gives
//! it (and a made-up, stable, locally administered one where it does not, as
//! macOS's Wi-Fi: [`synthetic_hardware_address`]). With only the loopback
//! interface (`--net=loopback`), it is `lo0` alone, as on a stack that has no
//! interface added yet (AmiNetXDuo's, whose source the newer calls follow).
//!
//! Only IPv4 is modelled, as the library's sockets are IPv4. An interface
//! counts if it is up, as in 4.4BSD, which does not look at the link: one
//! with no cable still makes its subnet "directly attached". On a Windows
//! host there is no `getifaddrs` and the host's interfaces are not modelled:
//! only the loopback network is local there.

use std::net::Ipv4Addr;

/// One IPv4 address of an interface, and the network it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv4Network {
    /// The interface's name (`en0`, `lo0`).
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
}

/// An interface as the guest's `ObtainInterfaceList()` and
/// `QueryInterfaceTagList()` describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInterface {
    /// The interface's name (`en0`, `lo0`); at most 15 bytes, as the calls
    /// that take one want.
    pub name: String,
    /// Its first IPv4 address, and the mask and broadcast address of the
    /// network it is on (`0.0.0.0` if it has no broadcast address).
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    /// The largest packet it carries.
    pub mtu: u32,
    /// Its hardware (Ethernet) address, if it has one.
    pub hardware: Option<[u8; 6]>,
    /// Whether the address is known not to change by itself: `lo0`'s is.
    /// The host's interfaces might have DHCP leases, which the host does not
    /// say through `getifaddrs`.
    pub address_is_static: bool,
}

/// The MTU of `lo0` on the hosts volamos runs on (BSD's and Linux's both use
/// 16384 or more; the figure only has to be plausible for a guest that sizes a
/// buffer by it).
const LOOPBACK_MTU: u32 = 16384;
/// What a host interface's MTU is taken to be if the host won't say.
const DEFAULT_MTU: u32 = 1500;
/// The name of the loopback interface to a guest, whatever the host calls its own.
const LOOPBACK_NAME: &str = "lo0";

/// The network of a stack that has only its loopback interface: `lo0`,
/// `127.0.0.1` with the class A mask. What `--net=loopback` guests have.
pub fn loopback_network() -> Ipv4Network {
    Ipv4Network {
        name: LOOPBACK_NAME.to_string(),
        address: Ipv4Addr::LOCALHOST,
        netmask: Ipv4Addr::new(255, 0, 0, 0),
    }
}

/// The interface of a stack that has only its loopback interface: `lo0`, with
/// no hardware address and no broadcast address.
pub fn loopback_interface() -> NetInterface {
    let net = loopback_network();
    NetInterface {
        name: net.name,
        address: net.address,
        netmask: net.netmask,
        broadcast: Ipv4Addr::UNSPECIFIED,
        mtu: LOOPBACK_MTU,
        hardware: None,
        address_is_static: true,
    }
}

/// The directed broadcast address of the network `address` is on with `mask`,
/// as 4.4BSD fills in an interface's: `0.0.0.0` for a host route (a mask of all
/// ones) or no mask.
fn broadcast_of(address: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    let mask = u32::from(netmask);
    if mask == 0 || mask == u32::MAX {
        return Ipv4Addr::UNSPECIFIED;
    }
    Ipv4Addr::from((u32::from(address) & mask) | !mask)
}

/// What `getifaddrs(3)` says about an interface that is up: an IPv4 address,
/// or its link-level data.
#[cfg(unix)]
enum RawEntry {
    Inet {
        name: String,
        address: Ipv4Addr,
        netmask: Ipv4Addr,
    },
    Link {
        name: String,
        hardware: Option<[u8; 6]>,
        mtu: Option<u32>,
    },
}

/// What macOS's `getifaddrs(3)` (and its routing socket) give a program that is
/// not privileged for an interface whose real hardware address it keeps
/// private, Wi-Fi's: this placeholder, not an address. The real one is shown
/// by `ifconfig` and `netstat`, which are privileged. A guest that took it for
/// an address would find every Mac on its network with the same one, so it is
/// dropped, and [`synthetic_hardware_address`] stands in.
#[cfg(target_os = "macos")]
const MACOS_PLACEHOLDER_HARDWARE: [u8; 6] = [2, 0, 0, 0, 0, 0];

/// A hardware address for an interface the host would not give one: stable
/// (the same for the same host and interface name), locally administered and
/// unicast (first byte `0x02`, the bits IEEE 802 sets aside for addresses
/// nobody registered), and different between interfaces and between hosts, so
/// a guest that needs an address to identify the interface has one that does
/// not collide with a real card's or with another interface's.
pub fn synthetic_hardware_address(host: &str, interface: &str) -> [u8; 6] {
    // FNV-1a over "host\0interface".
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in host
        .as_bytes()
        .iter()
        .chain(&[0])
        .chain(interface.as_bytes())
    {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    let h = hash.to_be_bytes();
    [0x02, h[3], h[4], h[5], h[6], h[7]]
}

/// The host's name, for [`synthetic_hardware_address`].
#[cfg(unix)]
fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is 256 bytes and gethostname writes at most that many.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    if !ok {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The hardware address and MTU in an `AF_LINK` entry (BSD's and macOS's
/// `sockaddr_dl`), if it has them. The MTU is `ifi_mtu`, at offset 8 of the
/// `if_data` that `ifa_data` points at (the same in the 32- and 64-bit
/// layouts).
#[cfg(target_os = "macos")]
fn link_data(ifa: &libc::ifaddrs) -> Option<(Option<[u8; 6]>, Option<u32>)> {
    if i32::from(unsafe { (*ifa.ifa_addr).sa_family }) != libc::AF_LINK {
        return None;
    }
    // SAFETY: an AF_LINK `ifa_addr` is a `sockaddr_dl`: `sdl_nlen` bytes of the
    // interface's name and then `sdl_alen` of its link-level address, from
    // `sdl_data` on, inside the `sdl_len` bytes the sockaddr has (which can be
    // more than the 12 `sdl_data` declares).
    let hardware = unsafe {
        let sdl = &*ifa.ifa_addr.cast::<libc::sockaddr_dl>();
        let (nlen, alen) = (usize::from(sdl.sdl_nlen), usize::from(sdl.sdl_alen));
        if alen == 6 && nlen + alen <= usize::from(sdl.sdl_len).saturating_sub(8) {
            let at = sdl.sdl_data.as_ptr().cast::<u8>().add(nlen);
            Some(std::array::from_fn(|k| *at.add(k)))
        } else {
            None
        }
    };
    // SAFETY: an AF_LINK entry's `ifa_data` is its `if_data`, whose
    // `ifi_mtu` is at offset 8, when it is not NULL.
    let mtu = (!ifa.ifa_data.is_null()).then(|| unsafe {
        ifa.ifa_data
            .cast::<u8>()
            .add(8)
            .cast::<u32>()
            .read_unaligned()
    });
    Some((hardware, mtu))
}

/// The hardware address in an `AF_PACKET` entry (Linux's `sockaddr_ll`); the
/// MTU is in sysfs, not here.
#[cfg(target_os = "linux")]
fn link_data(ifa: &libc::ifaddrs) -> Option<(Option<[u8; 6]>, Option<u32>)> {
    if i32::from(unsafe { (*ifa.ifa_addr).sa_family }) != libc::AF_PACKET {
        return None;
    }
    // SAFETY: an AF_PACKET `ifa_addr` is a `sockaddr_ll`.
    let sll = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_ll>() };
    let hardware = (sll.sll_halen == 6).then(|| std::array::from_fn(|k| sll.sll_addr[k]));
    Some((hardware, None))
}

/// No link-level data is read on other Unix hosts.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn link_data(_ifa: &libc::ifaddrs) -> Option<(Option<[u8; 6]>, Option<u32>)> {
    None
}

/// An interface's MTU as sysfs has it, on Linux.
#[cfg(target_os = "linux")]
fn sysfs_mtu(name: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{name}/mtu"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn sysfs_mtu(_name: &str) -> Option<u32> {
    None
}

/// The entries `getifaddrs(3)` gives for the interfaces that are up, in its
/// order.
#[cfg(unix)]
fn walk_ifaddrs() -> Vec<RawEntry> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` is only read through the pointers getifaddrs gave, and
    // freed once.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: a non-NULL `cursor` is an element of the list getifaddrs
        // returned, which stays valid until freeifaddrs below.
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        let up = ifa.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
        if !up || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `ifa_name` is a NUL-terminated string.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        if let Some((hardware, mtu)) = link_data(ifa) {
            // An all-zero address (`lo`'s on Linux) is no address.
            let hardware = hardware.filter(|mac| mac.iter().any(|&b| b != 0));
            #[cfg(target_os = "macos")]
            let hardware = hardware.filter(|mac| *mac != MACOS_PLACEHOLDER_HARDWARE);
            found.push(RawEntry::Link {
                name,
                hardware,
                mtu,
            });
            continue;
        }
        if ifa.ifa_netmask.is_null() {
            continue;
        }
        // SAFETY: `ifa_addr` is not NULL (checked above) and points at a
        // sockaddr, whose family field every kind of address has.
        if i32::from(unsafe { (*ifa.ifa_addr).sa_family }) != libc::AF_INET {
            continue;
        }
        // Only for an AF_INET entry (checked above): its address and its
        // netmask are `sockaddr_in`s.
        let v4 = |sa: *const libc::sockaddr| {
            // SAFETY: `sa` is a non-NULL pointer to the address or netmask
            // of an AF_INET entry, which is a `sockaddr_in`.
            let sin = unsafe { &*sa.cast::<libc::sockaddr_in>() };
            Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))
        };
        found.push(RawEntry::Inet {
            name,
            address: v4(ifa.ifa_addr),
            netmask: v4(ifa.ifa_netmask),
        });
    }
    // SAFETY: `list` came from a successful getifaddrs, and nothing borrows
    // from it any longer (the names were copied).
    unsafe { libc::freeifaddrs(list) };
    found
}

/// The IPv4 addresses of the host's interfaces that are up, in the order
/// `getifaddrs(3)` gives them. Empty where there is no `getifaddrs` (the
/// Windows host's network is not modelled).
#[cfg(unix)]
pub fn host_ipv4_networks() -> Vec<Ipv4Network> {
    walk_ifaddrs()
        .into_iter()
        .filter_map(|entry| match entry {
            RawEntry::Inet {
                name,
                address,
                netmask,
            } => Some(Ipv4Network {
                name,
                address,
                netmask,
            }),
            RawEntry::Link { .. } => None,
        })
        .collect()
}

#[cfg(not(unix))]
pub fn host_ipv4_networks() -> Vec<Ipv4Network> {
    Vec::new()
}

/// What a guest calls the host's interface `host_name`: the first loopback
/// interface (one with a 127/8 address) is [`LOOPBACK_NAME`], whatever the
/// host calls it, unless `lo0_taken`; every other keeps its name.
fn guest_interface_name(host_name: &str, loopback: bool, lo0_taken: bool) -> String {
    if loopback && !lo0_taken {
        LOOPBACK_NAME.to_string()
    } else {
        host_name.to_string()
    }
}

/// The host's interfaces that are up and have an IPv4 address (the
/// interface's first, if it has several), loopback ones included, with the
/// hardware address and MTU the host gives them. Names longer than 15 bytes
/// are left out: no call can ask for them.
#[cfg(unix)]
pub fn host_interfaces() -> Vec<NetInterface> {
    let entries = walk_ifaddrs();
    let host = host_name();
    let mut found: Vec<NetInterface> = Vec::new();
    // The host's names of the interfaces in `found`, which may be renamed there.
    let mut seen: Vec<&str> = Vec::new();
    for entry in &entries {
        let RawEntry::Inet {
            name,
            address,
            netmask,
        } = entry
        else {
            continue;
        };
        if name.len() > 15 || seen.contains(&name.as_str()) {
            continue;
        }
        let link = entries.iter().find_map(|e| match e {
            RawEntry::Link {
                name: n,
                hardware,
                mtu,
            } if n == name => Some((*hardware, *mtu)),
            _ => None,
        });
        let loopback = address.octets()[0] == 127;
        let (hardware, link_mtu) = link.unwrap_or((None, None));
        // The host gave none (macOS Wi-Fi, a tunnel): make one up rather than
        // leave a guest that wants an address with nothing. Not loopback's.
        let hardware =
            hardware.or_else(|| (!loopback).then(|| synthetic_hardware_address(&host, name)));
        // A host that reports an MTU of 0 (some virtual devices) has none to give.
        let mtu = link_mtu
            .filter(|&m| m > 0)
            .or_else(|| sysfs_mtu(name).filter(|&m| m > 0))
            .unwrap_or(if loopback { LOOPBACK_MTU } else { DEFAULT_MTU });
        // The Amiga's loopback interface is `lo0`; Linux's is `lo`. A guest
        // that asks for `lo0` by name finds the host's loopback under it.
        let guest_name = guest_interface_name(
            name,
            loopback,
            found.iter().any(|i| i.name == LOOPBACK_NAME),
        );
        seen.push(name);
        found.push(NetInterface {
            name: guest_name,
            address: *address,
            netmask: *netmask,
            broadcast: if loopback {
                Ipv4Addr::UNSPECIFIED
            } else {
                broadcast_of(*address, *netmask)
            },
            mtu,
            hardware,
            address_is_static: loopback,
        });
    }
    found
}

#[cfg(not(unix))]
pub fn host_interfaces() -> Vec<NetInterface> {
    Vec::new()
}

/// 4.4BSD's `in_localaddr()`, which Roadshow keeps the meaning of
/// (`In_LocalAddr()`): whether `address` is on a network this host is directly
/// attached to, that is, on the same network as the address of one of
/// `networks` (an interface with a zero mask has none). The loopback network,
/// `127.0.0.0/8`, is always local, as in AmiNetXDuo.
pub fn is_local_address(networks: &[Ipv4Network], address: Ipv4Addr) -> bool {
    if address.octets()[0] == 127 {
        return true;
    }
    let address = u32::from(address);
    networks.iter().any(|net| {
        let mask = u32::from(net.netmask);
        mask != 0 && address & mask == u32::from(net.address) & mask
    })
}

/// 4.4BSD's `in_canforward()` (`In_CanForward()`): whether datagrams for
/// `address` may be forwarded, which they may not if it is on the "this
/// network" (`0.x.x.x`) or the loopback network, a class D (multicast) address
/// or a class E (reserved) one. Not the private ranges of RFC 1918, which the
/// autodoc says are another matter.
pub fn can_forward(address: Ipv4Addr) -> bool {
    let net = address.octets()[0];
    net != 0 && net != 127 && net < 224
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(address: [u8; 4], mask: [u8; 4]) -> Ipv4Network {
        Ipv4Network {
            name: "en0".into(),
            address: Ipv4Addr::from(address),
            netmask: Ipv4Addr::from(mask),
        }
    }

    #[test]
    fn an_address_is_local_if_it_is_on_a_network_the_host_is_attached_to() {
        let lan = [net([192, 168, 1, 20], [255, 255, 255, 0])];
        assert!(is_local_address(&lan, Ipv4Addr::new(192, 168, 1, 99)));
        assert!(is_local_address(&lan, Ipv4Addr::new(192, 168, 1, 0)));
        assert!(!is_local_address(&lan, Ipv4Addr::new(192, 168, 2, 20)));
        assert!(!is_local_address(&lan, Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_local_address(&[], Ipv4Addr::new(8, 8, 8, 8)));
    }

    #[test]
    fn the_loopback_network_is_always_local_and_a_zero_mask_matches_nothing() {
        assert!(is_local_address(&[], Ipv4Addr::LOCALHOST));
        assert!(is_local_address(&[], Ipv4Addr::new(127, 9, 8, 7)));
        let none = [net([10, 0, 0, 1], [0, 0, 0, 0])];
        assert!(!is_local_address(&none, Ipv4Addr::new(10, 0, 0, 2)));
        assert!(is_local_address(
            &[loopback_network()],
            Ipv4Addr::new(127, 1, 2, 3)
        ));
        assert!(!is_local_address(
            &[loopback_network()],
            Ipv4Addr::new(10, 0, 0, 1)
        ));
    }

    #[test]
    fn can_forward_is_not_for_this_network_loopback_multicast_or_reserved() {
        for (addr, expected) in [
            ([8, 8, 8, 8], true),
            ([10, 1, 2, 3], true), // private (RFC 1918): forwardable here
            ([192, 168, 1, 1], true),
            ([169, 254, 1, 1], true),
            ([223, 255, 255, 255], true),
            ([0, 0, 0, 0], false),
            ([0, 1, 2, 3], false),
            ([127, 0, 0, 1], false),
            ([127, 255, 255, 255], false),
            ([224, 0, 0, 1], false),
            ([239, 255, 255, 255], false),
            ([240, 0, 0, 1], false),
            ([255, 255, 255, 255], false),
        ] {
            assert_eq!(can_forward(Ipv4Addr::from(addr)), expected, "{addr:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_host_has_a_loopback_interface_with_127_0_0_1() {
        let networks = host_ipv4_networks();
        assert!(
            networks.iter().any(|n| n.address == Ipv4Addr::LOCALHOST),
            "getifaddrs lists the loopback interface: {networks:?}"
        );
        assert!(is_local_address(&networks, Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn the_first_loopback_interface_is_lo0_and_the_rest_keep_their_names() {
        assert_eq!(guest_interface_name("lo", true, false), "lo0");
        assert_eq!(guest_interface_name("lo0", true, false), "lo0");
        assert_eq!(guest_interface_name("lo1", true, true), "lo1");
        assert_eq!(guest_interface_name("en0", false, false), "en0");
    }

    #[test]
    fn synthetic_hardware_addresses_are_stable_local_unicast_and_distinct() {
        let a = synthetic_hardware_address("mac", "en0");
        assert_eq!(a, synthetic_hardware_address("mac", "en0"), "stable");
        assert_eq!(a[0] & 0x03, 0x02, "locally administered, unicast");
        assert_ne!(a, synthetic_hardware_address("mac", "en1"), "per interface");
        assert_ne!(a, synthetic_hardware_address("other", "en0"), "per host");
        // The host and interface names are not run together.
        assert_ne!(
            synthetic_hardware_address("ab", "c"),
            synthetic_hardware_address("a", "bc")
        );
    }

    #[test]
    fn the_loopback_interface_is_lo0_with_no_hardware_or_broadcast_address() {
        let lo = loopback_interface();
        assert_eq!(lo.name, "lo0");
        assert_eq!(lo.address, Ipv4Addr::LOCALHOST);
        assert_eq!(lo.netmask, Ipv4Addr::new(255, 0, 0, 0));
        assert_eq!((lo.broadcast, lo.hardware), (Ipv4Addr::UNSPECIFIED, None));
        assert!(lo.address_is_static);
        assert!(lo.mtu >= 1500);
    }

    #[test]
    fn a_broadcast_address_fills_the_host_bits() {
        let b = |a: [u8; 4], m: [u8; 4]| broadcast_of(Ipv4Addr::from(a), Ipv4Addr::from(m));
        assert_eq!(
            b([192, 168, 1, 20], [255, 255, 255, 0]),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert_eq!(
            b([10, 1, 2, 3], [255, 0, 0, 0]),
            Ipv4Addr::new(10, 255, 255, 255)
        );
        assert_eq!(
            b([172, 16, 5, 9], [255, 255, 240, 0]),
            Ipv4Addr::new(172, 16, 15, 255)
        );
        // A host route and an interface with no mask have none.
        assert_eq!(
            b([10, 0, 0, 1], [255, 255, 255, 255]),
            Ipv4Addr::UNSPECIFIED
        );
        assert_eq!(b([10, 0, 0, 1], [0, 0, 0, 0]), Ipv4Addr::UNSPECIFIED);
    }

    #[cfg(unix)]
    #[test]
    fn the_hosts_interfaces_include_loopback_and_what_they_say_is_plausible() {
        let interfaces = host_interfaces();
        let lo = interfaces
            .iter()
            .find(|i| i.address == Ipv4Addr::LOCALHOST)
            .unwrap_or_else(|| panic!("no loopback interface in {interfaces:?}"));
        assert_eq!(
            lo.name, "lo0",
            "the host's loopback (`lo` on Linux) is lo0 to the guest"
        );
        assert_eq!(lo.hardware, None, "loopback has no hardware address");
        assert!(lo.address_is_static);
        for i in &interfaces {
            assert!(!i.name.is_empty() && i.name.len() <= 15, "{i:?}");
            assert!(i.mtu > 0, "an MTU: {i:?}");
            // Every interface but loopback has an address, made up if the host
            // gave none.
            assert_eq!(i.hardware.is_some(), i.address.octets()[0] != 127, "{i:?}");
            assert!(
                i.hardware.is_none_or(|mac| mac.iter().any(|&b| b != 0)),
                "no all-zero hardware address: {i:?}"
            );
        }
        // One entry per interface name.
        let mut names: Vec<_> = interfaces.iter().map(|i| &i.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), interfaces.len());
    }
}
