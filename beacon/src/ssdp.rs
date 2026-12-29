use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::{Semaphore, watch};

use crate::logging::Logger;
use crate::netutil::{self, NetInterface};
use crate::upnp::service::format_http_date;

const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const MAX_AGE: i64 = 1800;
const MULTICAST_TTL: u32 = 4;
const ALIVE_BURST: usize = 3;
const MAX_PENDING_REPLIES: usize = 64;
const ADDR_CHECK_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct SsdpConfig {
    pub udn: String,
    pub device_type: String,
    pub services: Vec<String>,
    pub location_path: String,
    pub http_port: u16,
    pub interface: String,
    pub server_string: String,
    pub log: Logger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    nt: String,
    usn: String,
}

pub struct SsdpServer {
    cfg: SsdpConfig,
    targets: Vec<Target>,
    boot_id: AtomicI64,
    joined: Mutex<HashSet<u32>>,
    addr_seen: Mutex<String>,
    send_mu: Mutex<()>,
    pending: Arc<Semaphore>,
}

impl SsdpServer {
    pub fn new(cfg: SsdpConfig) -> Arc<Self> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs() as i64;
        let boot = now_secs & 0x7fff_ffff;
        let targets = build_targets(&cfg.udn, &cfg.device_type, &cfg.services);
        Arc::new(Self {
            cfg,
            targets,
            boot_id: AtomicI64::new(boot.max(1)),
            joined: Mutex::new(HashSet::new()),
            addr_seen: Mutex::new(String::new()),
            send_mu: Mutex::new(()),
            pending: Arc::new(Semaphore::new(MAX_PENDING_REPLIES)),
        })
    }

    pub async fn run(self: Arc<Self>, mut stop_rx: watch::Receiver<bool>) -> Result<(), String> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .map_err(|e| format!("ssdp socket: {e}"))?;
        let _ = sock.set_reuse_address(true);
        #[cfg(unix)]
        let _ = sock.set_reuse_port(true);
        sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT).into())
            .map_err(|e| {
                format!(
                    "ssdp listen: {e} (is another UPnP/DLNA server already using port {SSDP_PORT}?)"
                )
            })?;
        let _ = sock.set_multicast_ttl_v4(MULTICAST_TTL);
        let _ = sock.set_multicast_loop_v4(false);
        let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

        // Enable IP_PKTINFO so M-SEARCH replies know which interface the query arrived on.
        let fd = sock.as_raw_fd();
        unsafe {
            let one: libc::c_int = 1;
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let sock = Arc::new(sock);
        let n = self.refresh_memberships(&sock);
        if n == 0 {
            self.cfg.log.warn(
                "ssdp: no multicast interface up yet; waiting for network",
                &[],
            );
        } else {
            self.cfg.log.info(
                "ssdp listening",
                &[
                    ("group", &"239.255.255.250:1900"),
                    ("interfaces", &n),
                    ("boot_id", &self.boot_id.load(Ordering::Relaxed)),
                ],
            );
        }

        let ann_self = self.clone();
        let ann_sock = sock.clone();
        let mut ann_stop = stop_rx.clone();
        let ann_task = tokio::spawn(async move {
            ann_self.announce(&ann_sock, &mut ann_stop).await;
            let mut interval = tokio::time::interval(Duration::from_secs((MAX_AGE / 3) as u64));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = wait_stop(&mut ann_stop) => break,
                    _ = interval.tick() => ann_self.announce(&ann_sock, &mut ann_stop).await,
                }
            }
        });

        let watch_self = self.clone();
        let watch_sock = sock.clone();
        let mut watch_stop = stop_rx.clone();
        let watch_task = tokio::spawn(async move {
            *watch_self
                .addr_seen
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                address_fingerprint(&watch_self.cfg.interface);
            let mut interval = tokio::time::interval(ADDR_CHECK_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = wait_stop(&mut watch_stop) => break,
                    _ = interval.tick() => {
                        let current = address_fingerprint(&watch_self.cfg.interface);
                        let changed = {
                            let mut seen = watch_self.addr_seen.lock().unwrap_or_else(|e| e.into_inner());
                            if current != *seen {
                                *seen = current;
                                true
                            } else {
                                false
                            }
                        };
                        if changed {
                            watch_self.byebye(&watch_sock);
                            let boot = watch_self.boot_id.fetch_add(1, Ordering::Relaxed) + 1;
                            watch_self.cfg.log.info("network addresses changed — re-announcing", &[("boot_id", &boot)]);
                            watch_self.refresh_memberships(&watch_sock);
                            watch_self.announce(&watch_sock, &mut watch_stop).await;
                        }
                    }
                }
            }
        });

        // Blocking read loop with 250ms SO_RCVTIMEO checks stop flag cleanly.
        let read_self = self.clone();
        let read_sock = sock.clone();
        let read_stop = stop_rx.clone();
        let rt_handle = tokio::runtime::Handle::current();
        let read_task = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 2048];
            while !*read_stop.borrow() {
                match recv_with_pktinfo(read_sock.as_raw_fd(), &mut buf) {
                    Ok((n, src, if_index)) => {
                        if let Ok(req) = std::str::from_utf8(&buf[..n]) {
                            read_self.handle_packet(
                                &rt_handle, &read_sock, req, src, if_index, &read_stop,
                            );
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => {
                        read_self.cfg.log.warn("ssdp read error", &[("err", &e)]);
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });

        wait_stop(&mut stop_rx).await;
        let _ = read_task.await;
        let _ = ann_task.await;
        let _ = watch_task.await;

        // Drain any brief in-flight M-SEARCH replies before sending byebye.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.pending.acquire_many(MAX_PENDING_REPLIES as u32),
        )
        .await;
        self.byebye(&sock);
        Ok(())
    }

    fn handle_packet(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        sock: &Arc<Socket>,
        req: &str,
        src: SocketAddrV4,
        if_index: u32,
        stop_rx: &watch::Receiver<bool>,
    ) {
        if !req.starts_with("M-SEARCH") {
            return;
        }
        if !header_value(req, "MAN").eq_ignore_ascii_case("ssdp:discover") {
            return;
        }
        let st = header_value(req, "ST");
        if st.is_empty() {
            return;
        }
        let matches: Vec<Target> = self
            .targets
            .iter()
            .filter(|t| st == "ssdp:all" || st == t.nt)
            .cloned()
            .collect();
        if matches.is_empty() {
            return;
        }
        let Some(location) = self.location_for(if_index) else {
            return;
        };
        let delay = jitter(header_value(req, "MX"));
        let Ok(permit) = self.pending.clone().try_acquire_owned() else {
            return;
        };
        let me = self.clone();
        let sock = sock.clone();
        let st = st.to_string();
        let mut stop = stop_rx.clone();
        rt.spawn(async move {
            let _permit = permit;
            if !delay.is_zero() {
                tokio::select! {
                    _ = wait_stop(&mut stop) => return,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            for t in &matches {
                let msg = me.search_response(&st, t, &location);
                if let Err(e) = sock.send_to(msg.as_bytes(), &src.into()) {
                    me.cfg
                        .log
                        .debug("ssdp respond failed", &[("dst", &src), ("err", &e)]);
                }
            }
        });
    }

    fn location_for(&self, if_index: u32) -> Option<String> {
        if !self.cfg.interface.is_empty() {
            let ip = netutil::primary_ipv4(&self.cfg.interface).ok()?;
            return Some(self.url_for(ip));
        }
        if let Some(ip) = netutil::interface_ipv4_by_index(if_index) {
            return Some(self.url_for(ip));
        }
        let ip = netutil::primary_ipv4("").ok()?;
        Some(self.url_for(ip))
    }

    fn url_for(&self, ip: Ipv4Addr) -> String {
        format!(
            "http://{ip}:{}{}",
            self.cfg.http_port, self.cfg.location_path
        )
    }

    fn search_response(&self, st: &str, t: &Target, location: &str) -> String {
        let resp_st = if st == "ssdp:all" { &t.nt } else { st };
        let date = format_http_date(SystemTime::now());
        let boot = self.boot_id.load(Ordering::Relaxed);
        format!(
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age={MAX_AGE}\r\n\
             DATE: {date}\r\n\
             EXT:\r\n\
             LOCATION: {location}\r\n\
             SERVER: {}\r\n\
             ST: {resp_st}\r\n\
             USN: {}\r\n\
             BOOTID.UPNP.ORG: {boot}\r\n\
             CONFIGID.UPNP.ORG: 1\r\n\r\n",
            self.cfg.server_string, t.usn
        )
    }

    async fn announce(&self, sock: &Socket, stop_rx: &mut watch::Receiver<bool>) {
        let Ok(ifaces) = netutil::multicast_interfaces(&self.cfg.interface) else {
            return;
        };
        let boot = self.boot_id.load(Ordering::Relaxed);
        let group = SocketAddrV4::new(MULTICAST_ADDR, SSDP_PORT).into();

        for burst in 0..ALIVE_BURST {
            if *stop_rx.borrow() {
                return;
            }
            {
                let _guard = self.send_mu.lock().unwrap_or_else(|e| e.into_inner());
                for ni in &ifaces {
                    if sock.set_multicast_if_v4(&ni.ipv4).is_err() {
                        continue;
                    }
                    let loc = self.url_for(ni.ipv4);
                    for t in &self.targets {
                        let msg = format!(
                            "NOTIFY * HTTP/1.1\r\n\
                             HOST: 239.255.255.250:1900\r\n\
                             CACHE-CONTROL: max-age={MAX_AGE}\r\n\
                             LOCATION: {loc}\r\n\
                             NT: {}\r\n\
                             NTS: ssdp:alive\r\n\
                             SERVER: {}\r\n\
                             USN: {}\r\n\
                             BOOTID.UPNP.ORG: {boot}\r\n\
                             CONFIGID.UPNP.ORG: 1\r\n\r\n",
                            t.nt, self.cfg.server_string, t.usn
                        );
                        let _ = sock.send_to(msg.as_bytes(), &group);
                    }
                }
            }
            if burst + 1 < ALIVE_BURST {
                tokio::select! {
                    _ = wait_stop(stop_rx) => return,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        }
    }

    fn byebye(&self, sock: &Socket) {
        let Ok(ifaces) = netutil::multicast_interfaces(&self.cfg.interface) else {
            return;
        };
        let boot = self.boot_id.load(Ordering::Relaxed);
        let group = SocketAddrV4::new(MULTICAST_ADDR, SSDP_PORT).into();
        let _guard = self.send_mu.lock().unwrap_or_else(|e| e.into_inner());
        for ni in &ifaces {
            if sock.set_multicast_if_v4(&ni.ipv4).is_err() {
                continue;
            }
            for t in &self.targets {
                let msg = format!(
                    "NOTIFY * HTTP/1.1\r\n\
                     HOST: 239.255.255.250:1900\r\n\
                     NT: {}\r\n\
                     NTS: ssdp:byebye\r\n\
                     USN: {}\r\n\
                     BOOTID.UPNP.ORG: {boot}\r\n\
                     CONFIGID.UPNP.ORG: 1\r\n\r\n",
                    t.nt, t.usn
                );
                let _ = sock.send_to(msg.as_bytes(), &group);
            }
        }
        self.cfg.log.info("ssdp sent byebye", &[]);
    }

    fn refresh_memberships(&self, sock: &Socket) -> usize {
        let ifaces: Vec<NetInterface> = match netutil::multicast_interfaces(&self.cfg.interface) {
            Ok(v) => v,
            Err(e) => {
                self.cfg
                    .log
                    .warn("ssdp: no usable multicast interface", &[("err", &e)]);
                return 0;
            }
        };
        let mut joined = self.joined.lock().unwrap_or_else(|e| e.into_inner());
        let mut live = HashSet::new();
        for ni in &ifaces {
            live.insert(ni.index);
            if joined.contains(&ni.index) {
                continue;
            }
            if let Err(e) = sock.join_multicast_v4(&MULTICAST_ADDR, &ni.ipv4) {
                self.cfg
                    .log
                    .debug("ssdp: join failed", &[("iface", &ni.name), ("err", &e)]);
                continue;
            }
            joined.insert(ni.index);
            self.cfg.log.info(
                "ssdp joined multicast group",
                &[("iface", &ni.name), ("ip", &ni.ipv4)],
            );
        }
        joined.retain(|idx| live.contains(idx));
        joined.len()
    }
}

fn build_targets(udn: &str, device_type: &str, services: &[String]) -> Vec<Target> {
    let mut ts = vec![
        Target {
            nt: "upnp:rootdevice".into(),
            usn: format!("{udn}::upnp:rootdevice"),
        },
        Target {
            nt: udn.into(),
            usn: udn.into(),
        },
        Target {
            nt: device_type.into(),
            usn: format!("{udn}::{device_type}"),
        },
    ];
    for svc in services {
        ts.push(Target {
            nt: svc.clone(),
            usn: format!("{udn}::{svc}"),
        });
    }
    ts
}

fn address_fingerprint(filter: &str) -> String {
    let Ok(ifaces) = netutil::multicast_interfaces(filter) else {
        return String::new();
    };
    let mut s = String::new();
    for ni in ifaces {
        s.push_str(&ni.name);
        s.push('=');
        s.push_str(&ni.ipv4.to_string());
        s.push(';');
    }
    s
}

fn jitter(mx: &str) -> Duration {
    let Ok(secs) = mx.trim().parse::<i64>() else {
        return Duration::ZERO;
    };
    if secs <= 0 {
        return Duration::ZERO;
    }
    let capped = secs.min(5) as u64;
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    let r = u64::from_le_bytes(b);
    Duration::from_nanos(r % (capped * 1_000_000_000))
}

fn header_value<'a>(msg: &'a str, name: &str) -> &'a str {
    for line in msg.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(name) {
            return v.trim().trim_matches('"');
        }
    }
    ""
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn recv_with_pktinfo(fd: libc::c_int, buf: &mut [u8]) -> io::Result<(usize, SocketAddrV4, u32)> {
    let mut src: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut ctrl = [0u8; 128];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = &mut src as *mut _ as *mut libc::c_void;
    msg.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = ctrl.len() as _;

    let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let ip = Ipv4Addr::from(u32::from_be(src.sin_addr.s_addr));
    let port = u16::from_be(src.sin_port);

    let mut if_index = 0u32;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::IPPROTO_IP && (*cmsg).cmsg_type == libc::IP_PKTINFO {
                let pkt = libc::CMSG_DATA(cmsg) as *const libc::in_pktinfo;
                if_index = (*pkt).ipi_ifindex as u32;
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok((n as usize, SocketAddrV4::new(ip, port), if_index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ssdp(iface: &str) -> Arc<SsdpServer> {
        SsdpServer::new(SsdpConfig {
            udn: "uuid:test-1234".into(),
            device_type: "urn:schemas-upnp-org:device:MediaServer:1".into(),
            services: vec!["urn:schemas-upnp-org:service:ContentDirectory:1".into()],
            location_path: "/rootDesc.xml".into(),
            http_port: 8322,
            interface: iface.into(),
            server_string: "Linux/1.0 UPnP/1.0 Beacon/test".into(),
            log: Logger::discard(),
        })
    }

    #[test]
    fn build_targets_shape() {
        let s = test_ssdp("");
        assert_eq!(s.targets.len(), 4);
        assert!(
            s.targets
                .iter()
                .any(|t| t.nt == "upnp:rootdevice" && t.usn == "uuid:test-1234::upnp:rootdevice")
        );
        assert!(
            s.targets
                .iter()
                .any(|t| t.nt == "uuid:test-1234" && t.usn == "uuid:test-1234")
        );
    }

    #[test]
    fn header_value_case_insensitive_and_unquoted() {
        let msg = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nmx: 3\r\nST: upnp:rootdevice\r\n\r\n";
        assert_eq!(header_value(msg, "HOST"), "239.255.255.250:1900");
        assert_eq!(header_value(msg, "MAN"), "ssdp:discover");
        assert_eq!(header_value(msg, "MX"), "3");
        assert_eq!(header_value(msg, "ST"), "upnp:rootdevice");
        assert_eq!(header_value(msg, "NOPE"), "");
    }

    #[test]
    fn jitter_bounds() {
        assert_eq!(jitter(""), Duration::ZERO);
        assert_eq!(jitter("0"), Duration::ZERO);
        assert_eq!(jitter("garbage"), Duration::ZERO);
        for _ in 0..50 {
            assert!(jitter("3") < Duration::from_secs(3));
            assert!(jitter("120") < Duration::from_secs(5));
        }
    }

    #[test]
    fn boot_id_url_and_search_response_gmt() {
        let s = test_ssdp("");
        let b = s.boot_id.load(Ordering::Relaxed);
        assert!(b > 0 && b <= 0x7fff_ffff);
        assert_eq!(
            s.url_for(Ipv4Addr::new(192, 168, 1, 50)),
            "http://192.168.1.50:8322/rootDesc.xml"
        );
        let resp = s.search_response(
            "upnp:rootdevice",
            &s.targets[0],
            "http://192.168.1.50:8322/rootDesc.xml",
        );
        for want in [
            "HTTP/1.1 200 OK",
            "CACHE-CONTROL: max-age=1800",
            "LOCATION: http://192.168.1.50:8322/rootDesc.xml",
            "ST: upnp:rootdevice",
            "USN: uuid:test-1234::upnp:rootdevice",
            "BOOTID.UPNP.ORG:",
            "EXT:",
            "GMT",
        ] {
            assert!(resp.contains(want), "missing {want} in {resp}");
        }
        assert!(!resp.contains("UTC"));
        assert!(resp.ends_with("\r\n\r\n"));
    }

    #[test]
    fn location_for_respects_interface_filter() {
        let s = test_ssdp("10.99.88.77");
        assert_eq!(
            s.location_for(1).unwrap(),
            "http://10.99.88.77:8322/rootDesc.xml"
        );
    }
}
