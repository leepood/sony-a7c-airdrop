//! Broadcom BCM4339 (`bcmdhd.ko`) AWDL radio layer for Sony ILCE-7C.
//!
//! Uses an IBSS (ad-hoc) cell on channel 6 with AWDL BSSID (`00:25:00:ff:94:73`):
//! - Receives Apple vendor Action frames via `nl80211` `NL80211_CMD_REGISTER_FRAME`.
//! - Sends Action frames via Broadcom `SIOCDEVPRIVATE` (`0x89f0`) `actframe` iovar.
//! - Sends/receives AWDL data frames via `AF_PACKET` `ETH_P_802_2` 802.3 SNAP frames.

use crate::{
    sys::{self, ioctl, Request},
    tune::Rate,
};
use anyhow::{Context, Result};
use owly_awdl::{frame::fc, Frame, MacAddr, BSSID, OUI};
use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    process::{Child, Command, Stdio},
};

const WL_BIN: &str = "/usr/bin/wl";
const HEADER: usize = 24;
const ADDRESSES: usize = 14;

// Generic Netlink / nl80211 constants
const GENERIC_CONTROL: u16 = 16;
const GET_FAMILY: u8 = 3;
const FAMILY_ID: u16 = 1;
const FAMILY_NAME: u16 = 2;
const REGISTER_FRAME: u8 = 58;
const FRAME: u8 = 59;
const ATTRIBUTE_INTERFACE: u16 = 3;
const ATTRIBUTE_FRAME: u16 = 51;
const ATTRIBUTE_MATCH: u16 = 91;
const ATTRIBUTE_TYPE: u16 = 101;
const NETLINK_HEADER: usize = 20;
const NLMSG_ERROR: u16 = 2;

// Broadcom wl_ioctl_t constants
const SIOCDEVPRIVATE: u32 = 0x89f0;
const WLC_GET_VAR: u32 = 262;
const WLC_SET_VAR: u32 = 263;
const WLC_IOCTL_MAGIC: u32 = 0x14e4_6c77;
const ACTFRAME: &[u8] = b"actframe\0";
const EVENT_MSGS: &[u8] = b"event_msgs\0";
/// `wl_af_params_t` header (channel, dwell, bssid, pad, dst_mac, len, packet_id) + data.
const PARAMETERS: usize = 28;
const DATA: usize = 1800;

#[repr(C)]
struct WlIoctl {
    command: u32,
    data: *mut u8,
    length: u32,
    set: u32,
    used: u32,
    needed: u32,
    driver: u32,
}

pub struct Radio {
    iface: CString,
    channel: u8,
    own: MacAddr,
    actions: OwnedFd,
    data: OwnedFd,
    control: OwnedFd,
    block: Vec<u8>,
    tx_buf: Vec<u8>,
    act_buf: Vec<u8>,
    act_prev_body_len: usize,
    number: u32,
    refused: u32,
    refused_rates: u32,
    setter: Option<Child>,
}

impl Radio {
    pub fn open(iface_name: &str, channel: u8) -> Result<Self> {
        let iface = CString::new(iface_name).context("invalid interface name")?;
        let index = sys::index(&iface)
            .with_context(|| format!("interface {iface_name} not found (is Wi-Fi up?)"))?;
        let own = read_mac(iface_name)?;

        let actions = sys::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_GENERIC)
            .context("open NETLINK_GENERIC socket")?;
        sys::set_recv_buffer(actions.as_raw_fd(), 128 * 1024);
        let mut block = vec![0u8; 16 * 1024];

        // Resolve nl80211 generic netlink family ID
        let name = attribute(FAMILY_NAME, b"nl80211\0");
        sys::send(&actions, &message(GENERIC_CONTROL, GET_FAMILY, 0, &name))
            .context("send GET_FAMILY nl80211")?;
        let answer = recv_blocking(&actions, &mut block, 1000)
            .context("wait for nl80211 GET_FAMILY reply")?;
        let (_, family_bytes) = attributes(answer)
            .find(|(kind, _)| *kind == FAMILY_ID)
            .context("nl80211 family not found (is cfg80211.ko loaded?)")?;
        let family = u16::from_ne_bytes(family_bytes.try_into().context("bad family id")?);

        // Register for Apple vendor-specific Action frames (category 127 + OUI 00:17:f2)
        let wanted = [
            attribute(ATTRIBUTE_INTERFACE, &index.to_ne_bytes()),
            attribute(ATTRIBUTE_TYPE, &fc::ACTION.to_ne_bytes()),
            attribute(ATTRIBUTE_MATCH, &[127, OUI[0], OUI[1], OUI[2]]),
        ]
        .concat();
        const NLM_F_ACK: u16 = 4;
        let register = message(family, REGISTER_FRAME, NLM_F_ACK, &wanted);
        sys::send(&actions, &register).context("send NL80211_CMD_REGISTER_FRAME")?;
        let reg_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let err_code = loop {
            let rem_ms = reg_deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis() as i32;
            anyhow::ensure!(rem_ms > 0, "timed out waiting for NL80211_CMD_REGISTER_FRAME ACK");
            let answer = recv_blocking(&actions, &mut block, rem_ms)
                .context("wait for NL80211_CMD_REGISTER_FRAME ACK")?;
            let msg_type = u16::from_ne_bytes(
                answer
                    .get(4..6)
                    .context("short netlink header")?
                    .try_into()
                    .unwrap(),
            );
            if msg_type == NLMSG_ERROR {
                break i32::from_ne_bytes(
                    answer
                        .get(16..20)
                        .context("short netlink ACK")?
                        .try_into()
                        .unwrap(),
                );
            }
        };
        anyhow::ensure!(
            err_code == 0,
            "NL80211_CMD_REGISTER_FRAME failed with errno {}",
            -err_code
        );

        let data = sys::packets(libc::SOCK_RAW, libc::ETH_P_802_2, index)
            .context("open AF_PACKET ETH_P_802_2 socket")?;
        // Right-size AF_PACKET TX/RX buffers for 5 GHz bursts while staying well inside 128 MiB RAM
        sys::set_send_buffer(data.as_raw_fd(), 256 * 1024);
        sys::set_recv_buffer(data.as_raw_fd(), 128 * 1024);
        let control = sys::socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
            .context("open AF_INET ioctl socket")?;

        let mut act_buf = vec![0u8; ACTFRAME.len() + PARAMETERS + DATA];
        act_buf[..ACTFRAME.len()].copy_from_slice(ACTFRAME);

        let radio = Self {
            iface,
            channel,
            own,
            actions,
            data,
            control,
            block,
            tx_buf: Vec::with_capacity(2048),
            act_buf,
            act_prev_body_len: 0,
            number: 0,
            refused: 0,
            refused_rates: 0,
            setter: None,
        };
        if let Err(err) = radio.enable_action_events() {
            eprintln!("[radio] WARN: enable_action_events failed: {err:#}");
        }
        Ok(radio)
    }

    /// Enable Broadcom firmware event_msgs bits 59, 60, 75, 79 (Action frame RX/TX events).
    fn enable_action_events(&self) -> Result<()> {
        let mut mask = [0u8; 32];
        mask[..EVENT_MSGS.len()].copy_from_slice(EVENT_MSGS);
        let mut get = WlIoctl {
            command: WLC_GET_VAR,
            data: mask.as_mut_ptr(),
            length: mask.len() as u32,
            set: 0,
            used: 0,
            needed: 0,
            driver: WLC_IOCTL_MAGIC,
        };
        let mut req = Request::new(&self.iface, &raw mut get);
        // SAFETY: wl_ioctl_t WLC_GET_VAR("event_msgs") reads bitmask into `mask`.
        unsafe { ioctl(&self.control, SIOCDEVPRIVATE, &mut req) }
            .context("WLC_GET_VAR event_msgs")?;

        let before: String = mask[..18].iter().rev().map(|b| format!("{b:02x}")).collect();
        // Set bits 59 (byte 7 bit 3), 60 (byte 7 bit 4), 75 (byte 9 bit 3), 79 (byte 9 bit 7)
        mask[7] |= 0x18;
        mask[9] |= 0x88;

        for mask_len in [18usize, 16, 20, 24] {
            let mut payload = Vec::with_capacity(EVENT_MSGS.len() + mask_len);
            payload.extend_from_slice(EVENT_MSGS);
            payload.extend_from_slice(&mask[..mask_len]);
            let mut set = WlIoctl {
                command: WLC_SET_VAR,
                data: payload.as_mut_ptr(),
                length: payload.len() as u32,
                set: 1,
                used: 0,
                needed: 0,
                driver: WLC_IOCTL_MAGIC,
            };
            let mut req = Request::new(&self.iface, &raw mut set);
            // SAFETY: wl_ioctl_t WLC_SET_VAR("event_msgs") writes updated bitmask.
            if unsafe { ioctl(&self.control, SIOCDEVPRIVATE, &mut req) }.is_ok() {
                let after: String = mask[..mask_len]
                    .iter()
                    .rev()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                eprintln!(
                    "[radio] event_msgs updated (len={mask_len}): before=0x{before} -> after=0x{after}"
                );
                return Ok(());
            }
        }
        anyhow::bail!("WLC_SET_VAR event_msgs rejected for all tried mask lengths (18/16/20/24)")
    }

    pub fn own(&self) -> MacAddr {
        self.own
    }

    pub fn channel(&self) -> u8 {
        self.channel
    }

    pub fn sockets(&self) -> [RawFd; 2] {
        [self.actions.as_raw_fd(), self.data.as_raw_fd()]
    }

    pub fn poll_setter(&mut self) {
        if let Some(ref mut child) = self.setter {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.refused_rates += u32::from(!status.success());
                    self.setter = None;
                }
                Ok(None) => {}
                Err(_) => {
                    self.refused_rates += 1;
                    self.setter = None;
                }
            }
        }
    }

    fn wait_for_setter(&mut self) {
        self.poll_setter();
        if let Some(mut child) = self.setter.take() {
            let ok = child.wait().is_ok_and(|s| s.success());
            self.refused_rates += u32::from(!ok);
        }
    }

    pub fn set_rate(&mut self, rate: Rate) {
        self.wait_for_setter();
        let band_cmd = if self.channel > 14 { "5g_rate" } else { "2g_rate" };
        let mut wl = Command::new(WL_BIN);
        wl.arg(band_cmd);
        match rate {
            Rate::Auto => {
                wl.arg("auto");
            }
            Rate::Legacy(r) => {
                wl.args(["-r", &r.to_string()]);
            }
            Rate::Ht(mcs) => {
                if self.channel > 14 {
                    wl.args(["-h", &mcs.to_string(), "-b", "20", "--sgi"]);
                } else {
                    wl.args(["-h", &mcs.to_string()]);
                }
            }
            Rate::Ht40(mcs) => {
                wl.args(["-h", &mcs.to_string(), "-b", "40", "--sgi"]);
            }
        }
        wl.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match wl.spawn() {
            Ok(child) => self.setter = Some(child),
            Err(err) => {
                self.refused_rates += 1;
                eprintln!("[radio] wl {band_cmd} spawn failed: {err}");
            }
        }
    }

    pub fn refused(&mut self) -> [u32; 2] {
        self.wait_for_setter();
        [self.refused, self.refused_rates]
    }

    pub fn send_action(&mut self, frame: &[u8]) -> io::Result<()> {
        self.number = self.number.wrapping_add(1);
        build_actframe_into(
            &mut self.act_buf,
            &mut self.act_prev_body_len,
            self.channel,
            frame,
            self.number,
        )?;
        let mut set = WlIoctl {
            command: WLC_SET_VAR,
            data: self.act_buf.as_mut_ptr(),
            length: self.act_buf.len() as u32,
            set: 1,
            used: 0,
            needed: 0,
            driver: WLC_IOCTL_MAGIC,
        };
        let mut request = Request::new(&self.iface, &raw mut set);
        // SAFETY: request holds wl_ioctl_t pointer for bcmdhd SIOCDEVPRIVATE.
        unsafe { ioctl(&self.control, SIOCDEVPRIVATE, &mut request) }
    }

    pub fn action_into(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
        while let Some(bytes) = sys::receive(&self.actions, &mut self.block)? {
            if bytes.get(16) == Some(&FRAME) {
                if let Some((_, frame)) =
                    attributes(bytes).find(|(kind, _)| *kind == ATTRIBUTE_FRAME)
                {
                    out.clear();
                    out.extend_from_slice(frame);
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn action(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        Ok(self.action_into(&mut out)?.then_some(out))
    }

    pub fn frame_into(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
        while let Some(bytes) = sys::receive(&self.data, &mut self.block)? {
            if from_802_3_into(bytes, out) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        Ok(self.frame_into(&mut out)?.then_some(out))
    }

    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        if frame.is_action() {
            if let Err(err) = self.send_action(&frame.bytes) {
                self.refused += 1;
                if self.refused <= 3 {
                    eprintln!("[radio] actframe refused (#{}): {err}", self.refused);
                }
            }
            return Ok(());
        }
        write_802_3(&mut self.tx_buf, self.own, frame);
        sys::send(&self.data, &self.tx_buf)
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        self.wait_for_setter();
    }
}

fn read_mac(iface: &str) -> Result<MacAddr> {
    let raw = std::fs::read_to_string(format!("/sys/class/net/{iface}/address"))
        .with_context(|| format!("read /sys/class/net/{iface}/address"))?;
    raw.trim()
        .parse()
        .ok()
        .with_context(|| format!("invalid MAC address: {}", raw.trim()))
}

fn recv_blocking<'a>(sock: &OwnedFd, buf: &'a mut [u8], timeout_ms: i32) -> Result<&'a [u8]> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(0) as u64);
    loop {
        let rem_ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pfd is a valid single pollfd struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!("timed out waiting for netlink reply (EINTR)");
                }
                continue;
            }
            return Err(err.into());
        }
        anyhow::ensure!(rc > 0, "timed out waiting for netlink reply (rc={rc})");
        return sys::receive(sock, buf)?.context("empty netlink reply");
    }
}

fn build_actframe_into(
    out: &mut [u8],
    prev_body_len: &mut usize,
    channel: u8,
    frame: &[u8],
    number: u32,
) -> io::Result<()> {
    if frame.len() < HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "action frame shorter than 802.11 header",
        ));
    }
    let body = &frame[HEADER..];
    if body.len() > DATA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "action frame body exceeds wl_af_params_t DATA capacity",
        ));
    }
    let base = ACTFRAME.len();
    out[base..base + 4].copy_from_slice(&u32::from(channel).to_le_bytes()); // channel
    out[base + 4..base + 8].copy_from_slice(&0u32.to_le_bytes()); // dwell_time
    out[base + 8..base + 14].copy_from_slice(&BSSID.0); // BSSID
    out[base + 14..base + 16].fill(0); // pad
    out[base + 16..base + 22].copy_from_slice(&frame[4..10]); // destination MAC
    out[base + 22..base + 24].copy_from_slice(&(body.len() as u16).to_le_bytes()); // len
    out[base + 24..base + 28].copy_from_slice(&number.to_le_bytes()); // packet_id
    let body_start = base + PARAMETERS;
    out[body_start..body_start + body.len()].copy_from_slice(body);
    if *prev_body_len > body.len() {
        out[body_start + body.len()..body_start + *prev_body_len].fill(0);
    }
    *prev_body_len = body.len();
    Ok(())
}

fn write_802_3(out: &mut Vec<u8>, own: MacAddr, frame: &Frame) {
    let body = &frame.bytes[HEADER..];
    let length = (body.len() as u16).to_be_bytes();
    out.clear();
    out.reserve(ADDRESSES + body.len());
    out.extend_from_slice(&frame.to.0);
    out.extend_from_slice(&own.0);
    out.extend_from_slice(&length);
    out.extend_from_slice(body);
}

fn from_802_3_into(bytes: &[u8], out: &mut Vec<u8>) -> bool {
    let Some(len_bytes) = bytes.get(12..ADDRESSES) else {
        return false;
    };
    let length = u16::from_be_bytes([len_bytes[0], len_bytes[1]]);
    let Some(body) = bytes.get(ADDRESSES..ADDRESSES + usize::from(length)) else {
        return false;
    };
    if !body.starts_with(&[0xaa, 0xaa, 3, OUI[0], OUI[1], OUI[2]]) {
        return false;
    }
    let kind = fc::DATA.to_le_bytes();
    out.clear();
    out.reserve(HEADER + body.len());
    out.extend_from_slice(&kind);
    out.extend_from_slice(&[0; 2]);
    out.extend_from_slice(&bytes[..12]);
    out.extend_from_slice(&BSSID.0);
    out.extend_from_slice(&[0; 2]);
    out.extend_from_slice(body);
    true
}

fn message(family: u16, command: u8, flags: u16, attributes: &[u8]) -> Vec<u8> {
    const NLM_F_REQUEST: u16 = 1;
    let mut msg = ((NETLINK_HEADER + attributes.len()) as u32)
        .to_ne_bytes()
        .to_vec();
    msg.extend(family.to_ne_bytes());
    msg.extend((NLM_F_REQUEST | flags).to_ne_bytes());
    msg.extend([0u8; 8]); // seq + pid
    msg.extend([command, 1, 0, 0]); // genlmsghdr: cmd, version, reserved
    msg.extend(attributes);
    msg
}

fn attribute(kind: u16, value: &[u8]) -> Vec<u8> {
    let mut bytes = (4 + value.len() as u16).to_ne_bytes().to_vec();
    bytes.extend(kind.to_ne_bytes());
    bytes.extend(value);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

fn attributes(message: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut rest = message.get(NETLINK_HEADER..).unwrap_or_default();
    std::iter::from_fn(move || {
        let length = usize::from(u16::from_ne_bytes(rest.get(..2)?.try_into().ok()?));
        if length < 4 || length > rest.len() {
            return None;
        }
        let kind = u16::from_ne_bytes(rest.get(2..4)?.try_into().ok()?);
        let value = rest.get(4..length)?;
        let step = length.next_multiple_of(4).min(rest.len());
        rest = &rest[step..];
        Some((kind & 0x3fff, value))
    })
}
