//! IPv6 `awdl0` virtual interface for Sony ILCE-7C.
//!
//! Supports two backends:
//! - `TunnelKind::Tun` (default): native `/dev/net/tun` (`IFF_TUN | IFF_NO_PI`), verified present on A7C.
//! - `TunnelKind::Sit`: GRKit-style `sit0` IPv6-in-IPv4 tunnel fallback (requires `route add -host 10.77.0.2 dev lo`).

use crate::sys::{self, check, ioctl, Request};
use anyhow::{Context, Result};
use owly_awdl::{Ipv6Packet, MacAddr};
use std::{
    ffi::CStr,
    fs::OpenOptions,
    io,
    mem::size_of,
    net::Ipv6Addr,
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    process::{Command, Stdio},
};

const NAME: &CStr = c"awdl0";
const MTU: i32 = 1450;
const TXQLEN: i32 = 256;

// Interface ioctls
const SIOCSIFFLAGS: u32 = 0x8914;
const SIOCSIFADDR: u32 = 0x8916;
const SIOCSIFMTU: u32 = 0x8922;
const SIOCDIFADDR: u32 = 0x8936;
const SIOCSIFTXQLEN: u32 = 0x8943;
const SIOCETHTOOL: u32 = 0x8946;
const SIOCADDTUNNEL: u32 = 0x89f1;
const SIOCDELTUNNEL: u32 = 0x89f2;
const TUNSETIFF: u32 = 0x4004_54ca;
const IFF_TUN: i16 = 0x0001;
const IFF_NO_PI: i16 = 0x1000;

// SIT fallback constants
const HERE: [u8; 4] = [127, 0, 0, 1];
const THERE: [u8; 4] = [10, 77, 0, 2];
const IPV4_HEADER: usize = 20;
const IPV6_IN_IPV4: u8 = 41;
const OFFLOADS: [u32; 4] = [0x17, 0x1f, 0x24, 0x19];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelKind {
    Tun,
    Sit,
}

#[repr(C)]
struct IpTunnelParm {
    name: [u8; 16],
    link: i32,
    flags_and_keys: [u32; 3],
    header: [u8; IPV4_HEADER],
}

#[repr(C)]
struct In6Ifreq {
    address: [u8; 16],
    prefix: u32,
    index: u32,
}

pub enum Tunnel {
    Tun(TunDevice),
    Sit(SitTunnel),
}

impl Tunnel {
    pub fn open(kind: TunnelKind, own: MacAddr) -> Result<Self> {
        match kind {
            TunnelKind::Tun => Ok(Self::Tun(TunDevice::open(own)?)),
            TunnelKind::Sit => Ok(Self::Sit(SitTunnel::open(own)?)),
        }
    }

    pub fn index(&self) -> u32 {
        match self {
            Self::Tun(t) => t.index,
            Self::Sit(s) => s.index,
        }
    }

    pub fn poll_fd(&self) -> RawFd {
        match self {
            Self::Tun(t) => t.tun.as_raw_fd(),
            Self::Sit(s) => s.packets.as_raw_fd(),
        }
    }

    pub fn receive(&mut self) -> io::Result<Option<Ipv6Packet>> {
        match self {
            Self::Tun(t) => t.receive(),
            Self::Sit(s) => s.receive(),
        }
    }

    pub fn deliver(&self, packet: &Ipv6Packet) {
        match self {
            Self::Tun(t) => t.deliver(packet),
            Self::Sit(s) => s.deliver(packet),
        }
    }
}

pub struct TunDevice {
    tun: OwnedFd,
    pub index: u32,
    block: Vec<u8>,
}

impl TunDevice {
    pub fn open(own: MacAddr) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/net/tun")
            .context("open /dev/net/tun")?;
        let tun: OwnedFd = file.into();

        let mut req = Request::new(NAME, IFF_TUN | IFF_NO_PI);
        // SAFETY: TUNSETIFF expects `struct ifreq` with ifr_flags set.
        unsafe { ioctl(&tun, TUNSETIFF, &mut req) }.context("TUNSETIFF awdl0")?;

        let index = sys::index(NAME).context("if_nametoindex awdl0")?;
        let control = sys::socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;

        // SAFETY: SIOCSIFMTU, SIOCSIFTXQLEN, and SIOCSIFFLAGS take integer/short fields in ifreq.
        unsafe {
            ioctl(&control, SIOCSIFMTU, &mut Request::new(NAME, MTU))
                .context("set awdl0 MTU")?;
            if let Err(err) = ioctl(&control, SIOCSIFTXQLEN, &mut Request::new(NAME, TXQLEN)) {
                eprintln!("[tunnel] WARN: SIOCSIFTXQLEN({TXQLEN}) failed: {err}");
            }
            let up = (libc::IFF_UP | libc::IFF_RUNNING) as i16;
            ioctl(&control, SIOCSIFFLAGS, &mut Request::new(NAME, up))
                .context("bring awdl0 UP")?;
        }
        set_ipv6_addr(index, SIOCSIFADDR, own.link_local())
            .context("assign link-local IPv6 to awdl0")?;

        Ok(Self {
            tun,
            index,
            block: vec![0u8; 4096],
        })
    }

    pub fn receive(&mut self) -> io::Result<Option<Ipv6Packet>> {
        loop {
            // SAFETY: reading into valid mutable buffer from TUN fd.
            let n = unsafe {
                libc::read(
                    self.tun.as_raw_fd(),
                    self.block.as_mut_ptr().cast(),
                    self.block.len(),
                )
            };
            match check(n as i64) {
                Ok(count) => {
                    if let Some(pkt) = Ipv6Packet::from_ip(self.block[..count].to_vec()) {
                        return Ok(Some(pkt));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub fn deliver(&self, packet: &Ipv6Packet) {
        // SAFETY: writing valid IPv6 packet bytes to TUN fd.
        let _ = unsafe {
            libc::write(
                self.tun.as_raw_fd(),
                packet.data.as_ptr().cast(),
                packet.data.len(),
            )
        };
    }
}

pub struct SitTunnel {
    control: OwnedFd,
    packets: OwnedFd,
    raw: OwnedFd,
    pub index: u32,
    block: Vec<u8>,
}

impl SitTunnel {
    pub fn open(own: MacAddr) -> Result<Self> {
        let _ = run_quiet("/sbin/ifconfig", &["lo", "up"]);
        let _ = run_quiet("/bin/busybox", &["route", "add", "-host", "10.77.0.2", "dev", "lo"]);
        let control = sys::socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
        remove_sit(&control);
        let mut params = IpTunnelParm {
            name: [0; 16],
            link: 0,
            flags_and_keys: [0; 3],
            header: ipv4_header(HERE, THERE),
        };
        params.name[..NAME.count_bytes()].copy_from_slice(NAME.to_bytes());
        params.header[6] = 0x40; // DF
        let mut req = Request::new(c"sit0", &raw mut params);
        // SAFETY: SIOCADDTUNNEL on sit0 takes ip_tunnel_parm pointer.
        unsafe { ioctl(&control, SIOCADDTUNNEL, &mut req) }.context("SIOCADDTUNNEL awdl0")?;
        let index = sys::index(NAME).context("if_nametoindex awdl0 (sit)")?;

        let tunnel = Self {
            packets: sys::packets(libc::SOCK_DGRAM, libc::ETH_P_IP, sys::index(c"lo")?)?,
            raw: sys::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_RAW)?,
            control,
            index,
            block: vec![0u8; 70_000],
        };

        let room: libc::c_int = 1024 * 1024;
        // SAFETY: SO_RCVBUFFORCE takes c_int.
        let _ = unsafe {
            libc::setsockopt(
                tunnel.packets.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUFFORCE,
                (&raw const room).cast(),
                size_of::<libc::c_int>() as u32,
            )
        };
        for offload in OFFLOADS {
            let mut val = [offload, 0];
            let mut req = Request::new(NAME, &raw mut val);
            // SAFETY: ethtool_value ioctl.
            let _ = unsafe { ioctl(&tunnel.control, SIOCETHTOOL, &mut req) };
        }
        // SAFETY: set MTU & bring UP.
        unsafe {
            ioctl(&tunnel.control, SIOCSIFMTU, &mut Request::new(NAME, MTU))?;
            let up = (libc::IFF_UP | libc::IFF_RUNNING) as i16;
            ioctl(&tunnel.control, SIOCSIFFLAGS, &mut Request::new(NAME, up))?;
        }
        set_ipv6_addr(index, SIOCSIFADDR, own.link_local())?;
        let _ = set_ipv6_addr(index, SIOCDIFADDR, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0x7f00, 1));
        Ok(tunnel)
    }

    pub fn receive(&mut self) -> io::Result<Option<Ipv6Packet>> {
        while let Some(bytes) = sys::receive(&self.packets, &mut self.block)? {
            if bytes.len() > IPV4_HEADER
                && bytes[9] == IPV6_IN_IPV4
                && bytes[16..IPV4_HEADER] == THERE
            {
                if let Some(pkt) = Ipv6Packet::from_ip(bytes[IPV4_HEADER..].to_vec()) {
                    return Ok(Some(pkt));
                }
            }
        }
        Ok(None)
    }

    pub fn deliver(&self, packet: &Ipv6Packet) {
        let len = IPV4_HEADER + packet.data.len();
        let mut stack = [0u8; 2048];
        let mut heap = Vec::new();
        let bytes: &mut [u8] = if len <= stack.len() {
            &mut stack[..len]
        } else {
            heap.resize(len, 0);
            &mut heap
        };
        bytes[..IPV4_HEADER].copy_from_slice(&ipv4_header(THERE, HERE));
        bytes[IPV4_HEADER..].copy_from_slice(&packet.data);
        // SAFETY: zero-initialized sockaddr_in.
        let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        to.sin_family = libc::AF_INET as u16;
        to.sin_addr.s_addr = u32::from_ne_bytes(HERE);
        // SAFETY: sendto raw IPv4 loopback packet.
        let _ = check(unsafe {
            libc::sendto(
                self.raw.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
                (&raw const to).cast(),
                size_of::<libc::sockaddr_in>() as u32,
            )
        } as i64);
    }
}

impl Drop for SitTunnel {
    fn drop(&mut self) {
        remove_sit(&self.control);
        let _ = run_quiet("/bin/busybox", &["route", "del", "-host", "10.77.0.2", "dev", "lo"]);
    }
}

fn run_quiet(bin: &str, args: &[&str]) -> io::Result<std::process::ExitStatus> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

fn remove_sit(control: &OwnedFd) {
    let mut unused = [0u8; size_of::<IpTunnelParm>()];
    let mut req = Request::new(NAME, &raw mut unused);
    // SAFETY: SIOCDELTUNNEL deletes named sit tunnel if it exists.
    let _ = unsafe { ioctl(control, SIOCDELTUNNEL, &mut req) };
}

fn set_ipv6_addr(index: u32, request: u32, addr: Ipv6Addr) -> io::Result<()> {
    let sock = sys::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0)?;
    let mut req = In6Ifreq {
        address: addr.octets(),
        prefix: 64,
        index,
    };
    // SAFETY: in6_ifreq matches Linux SIOCSIFADDR/SIOCDIFADDR for AF_INET6.
    unsafe { ioctl(&sock, request, &mut req) }
}

fn ipv4_header(from: [u8; 4], to: [u8; 4]) -> [u8; IPV4_HEADER] {
    let mut h = [0u8; IPV4_HEADER];
    h[0] = 0x45;
    h[8] = 64;
    h[9] = IPV6_IN_IPV4;
    h[12..16].copy_from_slice(&from);
    h[16..20].copy_from_slice(&to);
    h
}
