use std::ffi::CStr;
use std::net::{Ipv4Addr, UdpSocket};
use std::ptr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInterface {
    pub index: u32,
    pub name: String,
    pub ipv4: Ipv4Addr,
}

/// Returns the primary non-loopback IPv4 address, or the IP matching `filter` (IP or interface name).
pub fn primary_ipv4(filter: &str) -> Result<Ipv4Addr, String> {
    if !filter.is_empty() {
        if let Ok(ip) = filter.parse::<Ipv4Addr>() {
            return Ok(ip);
        }
        let all = enumerate_ipv4_interfaces(false)?;
        return all
            .into_iter()
            .find(|ni| ni.name == filter)
            .map(|ni| ni.ipv4)
            .ok_or_else(|| format!("interface {filter:?} has no IPv4 address"));
    }

    // UDP connect picks the kernel's default-route source IP without sending any packet.
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(std::net::SocketAddr::V4(addr)) = sock.local_addr()
        && !addr.ip().is_loopback()
        && !addr.ip().is_unspecified()
    {
        return Ok(*addr.ip());
    }

    enumerate_ipv4_interfaces(false)?
        .into_iter()
        .next()
        .map(|ni| ni.ipv4)
        .ok_or_else(|| "no suitable IPv4 interface found".to_string())
}

/// Returns all up, multicast-capable, non-loopback interfaces carrying an IPv4 address.
pub fn multicast_interfaces(filter: &str) -> Result<Vec<NetInterface>, String> {
    let want_ip = filter.parse::<Ipv4Addr>().ok();
    let all = enumerate_ipv4_interfaces(true)?;
    let out: Vec<NetInterface> = all
        .into_iter()
        .filter(|ni| {
            if filter.is_empty() {
                true
            } else if let Some(ip) = want_ip {
                ni.ipv4 == ip
            } else {
                ni.name == filter
            }
        })
        .collect();
    if out.is_empty() {
        if !filter.is_empty() {
            return Err(format!(
                "no up, multicast-capable IPv4 interface matches {filter:?}"
            ));
        }
        return Err("no up, multicast-capable IPv4 interface found".to_string());
    }
    Ok(out)
}

pub fn interface_ipv4_by_index(if_index: u32) -> Option<Ipv4Addr> {
    if if_index == 0 {
        return None;
    }
    enumerate_ipv4_interfaces(false)
        .ok()?
        .into_iter()
        .find(|ni| ni.index == if_index)
        .map(|ni| ni.ipv4)
}

fn enumerate_ipv4_interfaces(require_multicast: bool) -> Result<Vec<NetInterface>, String> {
    let mut addrs: *mut libc::ifaddrs = ptr::null_mut();
    // Safety: standard POSIX getifaddrs / freeifaddrs lifecycle.
    let rc = unsafe { libc::getifaddrs(&mut addrs) };
    if rc != 0 {
        return Err(format!(
            "getifaddrs failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut out = Vec::new();
    let mut seen = Vec::<u32>::new();
    let mut cur = addrs;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        if require_multicast && (flags & libc::IFF_MULTICAST) == 0 {
            continue;
        }
        let sa_family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        if sa_family != libc::AF_INET {
            continue;
        }
        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        let index = unsafe { libc::if_nametoindex(ifa.ifa_name) };
        if index == 0 || seen.contains(&index) {
            continue;
        }
        seen.push(index);
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        out.push(NetInterface {
            index,
            name,
            ipv4: ip,
        });
    }
    unsafe { libc::freeifaddrs(addrs) };
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}
