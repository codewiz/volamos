//! The network interfaces a guest's `bsdsocket.library` sees, for the calls
//! that ask about them: `In_LocalAddr()` first (and, to come, the interface
//! list and `QueryInterfaceTagList()`).
//!
//! What the guest sees depends on [`crate::bsdsocket::NetAccess`]. With the
//! host's network, its interfaces are the host's, read through
//! `getifaddrs(3)`: a program that asks "what is my address?" gets a true
//! answer, and the hardware address is the machine's own, so that network
//! tools that use it are not told something made up. With only the loopback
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

/// The network of a stack that has only its loopback interface: `lo0`,
/// `127.0.0.1` with the class A mask. What `--net=loopback` guests have.
pub fn loopback_network() -> Ipv4Network {
    Ipv4Network {
        name: "lo0".to_string(),
        address: Ipv4Addr::LOCALHOST,
        netmask: Ipv4Addr::new(255, 0, 0, 0),
    }
}

/// The IPv4 addresses of the host's interfaces that are up, in the order
/// `getifaddrs(3)` gives them. Empty where there is no `getifaddrs` (the
/// Windows host's network is not modelled).
#[cfg(unix)]
pub fn host_ipv4_networks() -> Vec<Ipv4Network> {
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
        if !up || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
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
        found.push(Ipv4Network {
            // SAFETY: `ifa_name` is a NUL-terminated string.
            name: unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned(),
            address: v4(ifa.ifa_addr),
            netmask: v4(ifa.ifa_netmask),
        });
    }
    // SAFETY: `list` came from a successful getifaddrs, and nothing borrows
    // from it any longer (the names were copied).
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(not(unix))]
pub fn host_ipv4_networks() -> Vec<Ipv4Network> {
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
}
