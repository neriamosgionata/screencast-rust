//! Network interface helpers: locate the Wi-Fi Direct group interface and
//! its IPv4 address.

use std::ffi::CStr;
use std::net::Ipv4Addr;

use tracing::debug;

/// Return `(interface_name, ipv4_address)` for active P2P group interfaces
/// (NetworkManager names them `p2p-<parent>-<n>`, e.g. `p2p-wlp5s0-0`).
pub fn p2p_ipv4_interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut result = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            debug!(
                "getifaddrs failed: {}",
                std::io::Error::last_os_error()
            );
            return result;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            if !name.starts_with("p2p-") || name.starts_with("p2p-dev-") {
                continue;
            }
            let family = (*ifa.ifa_addr).sa_family as i32;
            if family != libc::AF_INET {
                continue;
            }
            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !result.iter().any(|(n, _)| n == &name) {
                result.push((name, ip));
            }
        }
        libc::freeifaddrs(ifap);
    }
    result
}

/// First P2P group interface and its IPv4 address, if present.
pub fn first_p2p_ipv4() -> Option<(String, Ipv4Addr)> {
    p2p_ipv4_interfaces().into_iter().next()
}
