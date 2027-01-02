//! TCP header inspection and rewriting for the AWDL TCP relay.

use owly_awdl::{Ipv6Packet, MacAddr};

const IP: usize = 40;
const TCP: u8 = 6;
const HEADER: usize = 20;
pub const HEADER_TOTAL: usize = IP + HEADER;

pub const FIN: u8 = 1;
pub const SYN: u8 = 2;
pub const RST: u8 = 4;
pub const ACK: u8 = 16;

const END: u8 = 0;
const PADDING: u8 = 1;
const SCALE: u8 = 3;
const HELD: u8 = 5;
const TIME: u8 = 8;

pub fn after(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

pub struct Header {
    pub ports: [u16; 2],
    pub start: u32,
    pub end: u32,
    pub answer: u32,
    pub flags: u8,
    pub window: u16,
    pub scale: Option<u8>,
    pub held: [(u32, u32); 4],
    pub held_len: u8,
}

impl Header {
    pub fn read(packet: &Ipv6Packet) -> Option<Self> {
        let tcp = packet.data.get(IP..).filter(|_| packet.data[6] == TCP)?;
        if tcp.len() < HEADER {
            return None;
        }
        let short = |at: usize| u16::from_be_bytes([tcp[at], tcp[at + 1]]);
        let size = usize::from(tcp[12] >> 4) * 4;
        let body = tcp.len().checked_sub(size.max(HEADER))? as u32;
        let flags = tcp[13];
        let marks = u32::from(flags & SYN != 0) + u32::from(flags & FIN != 0);
        let start = long(tcp, 4);
        let mut header = Self {
            ports: [short(0), short(2)],
            start,
            end: start.wrapping_add(body + marks),
            answer: long(tcp, 8),
            flags,
            window: short(14),
            scale: None,
            held: [(0, 0); 4],
            held_len: 0,
        };
        for (at, length) in options(&tcp[..size.max(HEADER)]) {
            match (tcp[at], length) {
                (SCALE, 3) => header.scale = Some(tcp[at + 2].min(14)),
                (HELD, _) => {
                    let mut pos = at + 2;
                    while pos + 8 <= at + length && usize::from(header.held_len) < header.held.len()
                    {
                        header.held[usize::from(header.held_len)] =
                            (long(tcp, pos), long(tcp, pos + 4));
                        header.held_len += 1;
                        pos += 8;
                    }
                }
                _ => {}
            }
        }
        Some(header)
    }

    pub fn held_blocks(&self) -> &[(u32, u32)] {
        &self.held[..usize::from(self.held_len)]
    }
}

fn long(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn options(header: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut at = HEADER;
    std::iter::from_fn(move || {
        while at < header.len() && header[at] != END {
            if header[at] == PADDING {
                at += 1;
                continue;
            }
            let length = header.get(at + 1).map_or(0, |l| usize::from(*l));
            if length < 2 || at + length > header.len() {
                at = header.len();
                return None;
            }
            let found = (at, length);
            at += length;
            return Some(found);
        }
        None
    })
}

pub fn set_start(packet: &mut Ipv6Packet, start: u32) {
    packet.data[IP + 4..IP + 8].copy_from_slice(&start.to_be_bytes());
}

pub fn set_answer(packet: &mut Ipv6Packet, answer: u32, window: Option<u16>) {
    packet.data[IP + 8..IP + 12].copy_from_slice(&answer.to_be_bytes());
    if let Some(window) = window {
        packet.data[IP + 14..IP + 16].copy_from_slice(&window.to_be_bytes());
    }
}

pub fn drop_options(packet: &mut Ipv6Packet) {
    let tcp = &mut packet.data[IP..];
    let size = (usize::from(tcp[12] >> 4) * 4).clamp(HEADER, tcp.len());
    let mut at = HEADER;
    while at < size && tcp[at] != END {
        if tcp[at] == PADDING {
            at += 1;
            continue;
        }
        let length = tcp.get(at + 1).map_or(0, |l| usize::from(*l));
        if length < 2 || at + length > size {
            break;
        }
        if matches!(tcp[at], TIME | HELD) {
            tcp[at..at + length].fill(PADDING);
        }
        at += length;
    }
}

pub fn answer_to_template(
    template: &[u8; HEADER_TOTAL],
    host: MacAddr,
    device: MacAddr,
    start: u32,
    answer: u32,
    window: u16,
) -> Ipv6Packet {
    let mut data = template.to_vec();
    data[4..6].copy_from_slice(&(HEADER as u16).to_be_bytes());
    data[8..24].copy_from_slice(&template[24..40]);
    data[24..40].copy_from_slice(&template[8..24]);
    data[IP..IP + 2].copy_from_slice(&template[IP + 2..IP + 4]);
    data[IP + 2..IP + 4].copy_from_slice(&template[IP..IP + 2]);
    data[IP + 12..].copy_from_slice(&[5 << 4, ACK, 0, 0, 0, 0, 0, 0]);
    let mut reply = Ipv6Packet {
        src: device,
        dst: host,
        data,
    };
    set_start(&mut reply, start);
    set_answer(&mut reply, answer, Some(window));
    seal(&mut reply);
    reply
}

/// Build an RFC 9293 Zero-Window / keepalive probe ACK packet directed from host -> peer.
pub fn probe_to_peer(
    template: &[u8; HEADER_TOTAL],
    host: MacAddr,
    device: MacAddr,
    start: u32,
    answer: u32,
    window: u16,
) -> Ipv6Packet {
    let mut data = template.to_vec();
    data[4..6].copy_from_slice(&(HEADER as u16).to_be_bytes());
    data[IP + 12..].copy_from_slice(&[5 << 4, ACK, 0, 0, 0, 0, 0, 0]);
    let mut probe = Ipv6Packet {
        src: host,
        dst: device,
        data,
    };
    set_start(&mut probe, start);
    set_answer(&mut probe, answer, Some(window));
    seal(&mut probe);
    probe
}

pub fn seal(packet: &mut Ipv6Packet) {
    packet.data[IP + 16..IP + 18].fill(0);
    let s = !sum(packet);
    packet.data[IP + 16..IP + 18].copy_from_slice(&s.to_be_bytes());
}

fn sum(packet: &Ipv6Packet) -> u16 {
    let length = (packet.data.len() - IP) as u32;
    let mut total = length + u32::from(TCP);
    let mut chunks = packet.data[8..].chunks_exact(4);
    for chunk in &mut chunks {
        total += u32::from(u16::from_be_bytes([chunk[0], chunk[1]]));
        total += u32::from(u16::from_be_bytes([chunk[2], chunk[3]]));
    }
    let mut pairs = chunks.remainder().chunks_exact(2);
    for pair in &mut pairs {
        total += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let Some(&last) = pairs.remainder().first() {
        total += u32::from(u16::from_be_bytes([last, 0]));
    }
    while total >> 16 != 0 {
        total = (total & 0xffff) + (total >> 16);
    }
    total as u16
}
