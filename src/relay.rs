//! AWDL-aware TCP split-proxy relay (adapted from GRKit's `relay.rs`).
//!
//! Decouples Linux's congestion control & RTO backoff from AWDL channel hopping:
//! - Immediately ACKs local Linux TCP segments into a 1 MiB buffer.
//! - Bursts paced segments (aligned with A-MPDU BA window) during on-channel AWDL slots.
//! - Fast-retransmits missed segments immediately on SACK / per-segment timeout without
//!   collapsing cwnd when the peer leaves the channel.

use crate::tcp::{self, after, Header, ACK, FIN, HEADER_TOTAL, RST, SYN};
use owly_awdl::{Ipv6Packet, MacAddr, Time};
use std::collections::VecDeque;

const ROOM: u32 = 384 * 1024;
const FEWEST: usize = 4;
const RESUME: usize = 16;
const MOST: usize = 36;
const WAKE_MIN: u64 = 500;
const SLOT_TAIL_WAIT: u64 = 1_000;
const BUSY: usize = 16;
const ANSWER: u64 = 75_000;
const FASTEST: u64 = 2_000;
const ORDER: u64 = 25_000;
const REORDER: u64 = 8;
const SILENCE: u64 = 500_000;
const PERSIST: u64 = 500_000;
const FORGOTTEN: u64 = 2_000_000;
const GONE: u64 = 60_000_000;
const CLOSED_IDLE: u64 = 5_000_000;
const CONNECTIONS: usize = 32;
pub const ECHO: u16 = 0x4138;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Waits,
    Sent { at: Time, seq: u64 },
    Held,
}

struct Segment {
    start: u32,
    end: u32,
    packet: Ipv6Packet,
    state: State,
    again: bool,
}

struct Connection {
    host: MacAddr,
    device: MacAddr,
    ports: [u16; 2],
    segments: VecDeque<Segment>,
    taken: u32,
    went: u32,
    edge: u32,
    ready: bool,
    scale: u8,
    template: [u8; HEADER_TOTAL],
    has: u32,
    answer: bool,
    shown: u32,
    limit: usize,
    before: usize,
    present: bool,
    tx_seq: u64,
    moved: Time,
    active: Time,
    open: bool,
}

#[derive(Default)]
pub struct Relay {
    connections: VecDeque<Connection>,
    sent: u32,
    again: u32,
    longest: u64,
    arrived: u64,
}

impl Relay {
    pub fn host_sent(&mut self, now: Time, mut packet: Ipv6Packet) -> Option<Ipv6Packet> {
        let Some(header) = Header::read(&packet) else {
            return Some(packet);
        };
        let known = |one: &Connection| one.device == packet.dst && one.ports == header.ports;
        let index = self.connections.iter().position(known);
        if header.flags & (SYN | ACK) == SYN {
            if index.is_some_and(|i| self.connections[i].went == header.end) {
                return None;
            }
            if let Some(i) = index {
                self.connections.remove(i);
            }
            tcp::drop_options(&mut packet);
            tcp::seal(&mut packet);
            if self.connections.len() == CONNECTIONS {
                self.connections.pop_front();
            }
            self.connections
                .push_back(Connection::new(now, &header, packet));
            return None;
        }
        let Some(index) = index else {
            return Some(packet);
        };
        let one = &mut self.connections[index];
        if header.flags & RST != 0 {
            tcp::set_start(&mut packet, one.reached());
            tcp::seal(&mut packet);
            self.connections.remove(index);
            return Some(packet);
        }
        one.has = header.answer;
        if header.start == header.end {
            tcp::set_start(&mut packet, one.went);
            tcp::seal(&mut packet);
            return Some(packet);
        }
        one.answer = true;
        if header.start == one.taken && one.open {
            one.taken = header.end;
            one.open = header.flags & FIN == 0;
            if one.segments.is_empty() {
                one.moved = now;
            }
            one.segments.push_back(Segment {
                start: header.start,
                end: header.end,
                packet,
                state: State::Waits,
                again: false,
            });
        }
        None
    }

    pub fn device_sent(&mut self, now: Time, mut packet: Ipv6Packet) -> Option<Ipv6Packet> {
        let Some(header) = Header::read(&packet) else {
            return Some(packet);
        };
        let [from, to] = header.ports;
        let known = |one: &Connection| one.device == packet.src && one.ports == [to, from];
        let Some(index) = self.connections.iter().position(known) else {
            return Some(packet);
        };
        let one = &mut self.connections[index];
        one.active = now;
        let mut window = None;
        if header.flags & ACK != 0 && !after(header.answer, one.went) {
            if header.flags & SYN != 0 {
                if one.ready {
                    return None;
                }
                one.ready = true;
                one.scale = header.scale.unwrap_or(0);
                one.edge = header.answer.wrapping_add(header.window.into());
                one.has = header.end;
            } else {
                let size = u32::from(header.window) << one.scale;
                let edge = header.answer.wrapping_add(size);
                if after(edge, one.edge) {
                    one.edge = edge;
                }
                window = Some(one.window());
            }
            let (pause, arrived) = one.answered(now, &header);
            self.arrived += arrived;
            self.longest = self.longest.max(pause);
        }
        if header.flags & RST != 0 {
            tcp::set_answer(&mut packet, one.taken, None);
            tcp::seal(&mut packet);
            self.connections.remove(index);
            return Some(packet);
        }
        if header.start == header.end {
            return None;
        }
        tcp::set_answer(&mut packet, one.taken, window);
        tcp::drop_options(&mut packet);
        tcp::seal(&mut packet);
        Some(packet)
    }

    pub fn for_host_into(&mut self, out: &mut Vec<Ipv6Packet>) {
        out.clear();
        for one in &mut self.connections {
            if let Some(pkt) = one.reply() {
                out.push(pkt);
            }
        }
    }

    pub fn for_devices_into(
        &mut self,
        now: Time,
        own: MacAddr,
        there: impl Fn(MacAddr) -> bool,
        due: &mut Vec<Ipv6Packet>,
    ) {
        due.clear();
        self.connections.retain(|one| {
            if !one.segments.is_empty() && now.since(one.moved) > GONE {
                return false;
            }
            if !one.open && one.segments.is_empty() && now.since(one.active) > CLOSED_IDLE {
                return false;
            }
            true
        });
        for one in &mut self.connections {
            if !there(one.device) {
                one.present = false;
                continue;
            }
            let count = due.len();
            self.again += one.send(now, due);
            self.sent += (due.len() - count) as u32;
            if due.len() > count {
                one.active = now;
            } else if one.open && one.segments.is_empty() && now.since(one.active) >= SILENCE {
                one.active = now;
                due.push(Ipv6Packet::echo_request(own, one.device, ECHO, 0, &[]));
            }
        }
    }

    pub fn next_wake(
        &self,
        now: Time,
        send_wait: impl Fn(MacAddr) -> Option<u64>,
        present: impl Fn(MacAddr) -> bool,
    ) -> Option<u64> {
        let mut wake: Option<u64> = None;
        let mut bump = |us: u64| {
            wake = Some(wake.map_or(us, |cur| cur.min(us)));
        };
        for one in &self.connections {
            if one.segments.is_empty() {
                if one.open && present(one.device) {
                    let rem = SILENCE.saturating_sub(now.since(one.active));
                    bump(rem.max(WAKE_MIN));
                }
                continue;
            }
            match send_wait(one.device) {
                Some(0) => {
                    if !present(one.device) {
                        // In LEAVES tail of current slot; re-check shortly for slot transition.
                        bump(SLOT_TAIL_WAIT);
                    } else if let Some(last) = one.newest_sent() {
                        let elapsed = now.since(last.max(one.moved));
                        let rem = ANSWER.saturating_sub(elapsed);
                        bump(rem.max(WAKE_MIN));
                    } else if one.has_held() {
                        let rem = FORGOTTEN.saturating_sub(now.since(one.moved));
                        bump(rem.max(WAKE_MIN));
                    } else if one.zero_window_stalled() {
                        let rem = PERSIST.saturating_sub(now.since(one.active));
                        bump(rem.max(WAKE_MIN));
                    }
                }
                Some(w) => bump(w.max(WAKE_MIN)),
                None => {}
            }
        }
        wake
    }

    pub fn arrived(&self) -> u64 {
        self.arrived
    }

    pub fn in_flight_bytes(&self) -> u64 {
        self.connections
            .iter()
            .map(Connection::in_flight_bytes)
            .sum()
    }

    pub fn busy_with(&self) -> Option<MacAddr> {
        self.connections
            .iter()
            .find(|one| one.segments.len() >= BUSY)
            .map(|one| one.device)
    }

    pub fn report(&self) -> String {
        let longest = self.longest as f32 / 1e6;
        format!(
            "relay: {} pkts, {} retx, max_pause={longest:.1}s",
            self.sent, self.again
        )
    }
}

impl Connection {
    fn new(now: Time, header: &Header, packet: Ipv6Packet) -> Self {
        let mut template = [0u8; HEADER_TOTAL];
        template.copy_from_slice(&packet.data[..HEADER_TOTAL]);
        let host = packet.src;
        let device = packet.dst;
        let first = Segment {
            start: header.start,
            end: header.end,
            packet,
            state: State::Waits,
            again: false,
        };
        Self {
            host,
            device,
            ports: header.ports,
            segments: VecDeque::from([first]),
            taken: header.end,
            went: header.end,
            edge: header.end,
            ready: false,
            scale: 0,
            template,
            has: 0,
            answer: false,
            shown: header.end,
            limit: FEWEST,
            before: MOST / 2,
            present: false,
            tx_seq: 0,
            moved: now,
            active: now,
            open: true,
        }
    }

    fn reached(&self) -> u32 {
        self.segments.front().map_or(self.taken, |first| first.start)
    }

    fn window(&self) -> u16 {
        let room = ROOM.saturating_sub(self.taken.wrapping_sub(self.reached()));
        u16::try_from(room >> self.scale).unwrap_or(u16::MAX)
    }

    fn reply(&mut self) -> Option<Ipv6Packet> {
        let window = self.window();
        let end = self.taken.wrapping_add(u32::from(window) << self.scale);
        let grew = after(end, self.shown.wrapping_add(ROOM / 8));
        if !self.ready || !(self.answer || grew) {
            return None;
        }
        self.answer = false;
        self.shown = end;
        Some(tcp::answer_to_template(
            &self.template,
            self.host,
            self.device,
            self.has,
            self.taken,
            window,
        ))
    }

    fn newest_sent(&self) -> Option<Time> {
        let mut newest: Option<Time> = None;
        for seg in &self.segments {
            if after(seg.end, self.went) {
                break;
            }
            if let State::Sent { at, .. } = seg.state {
                newest = newest.max(Some(at));
            }
        }
        newest
    }

    fn has_held(&self) -> bool {
        for seg in &self.segments {
            if after(seg.end, self.went) {
                break;
            }
            if seg.state == State::Held {
                return true;
            }
        }
        false
    }

    fn zero_window_stalled(&self) -> bool {
        self.ready
            && self
                .segments
                .iter()
                .any(|seg| seg.state == State::Waits && after(seg.end, self.edge))
    }

    fn in_flight_bytes(&self) -> u64 {
        let mut total = 0u64;
        for seg in &self.segments {
            if after(seg.end, self.went) {
                break;
            }
            if matches!(seg.state, State::Sent { .. }) {
                total += seg.packet.data.len() as u64;
            }
        }
        total
    }

    fn answered(&mut self, now: Time, header: &Header) -> (u64, u64) {
        let (mut count, mut newest_at, mut newest_seq) = (0usize, None, None);
        let mut arrived = 0u64;
        let mut mark = |seg: &Segment| {
            count += 1;
            arrived += seg.packet.data.len() as u64;
            if let State::Sent { at, seq } = seg.state {
                if !seg.again || now.since(at) >= FASTEST {
                    newest_at = newest_at.max(Some(at));
                    newest_seq = newest_seq.max(Some(seq));
                }
            }
        };
        while let Some(first) = self.segments.front() {
            if after(first.end, header.answer) {
                break;
            }
            if first.state != State::Held {
                mark(first);
            }
            self.segments.pop_front();
        }
        let held_blocks = header.held_blocks();
        if !held_blocks.is_empty() {
            for seg in &mut self.segments {
                if after(seg.end, self.went) {
                    break;
                }
                let inside = |(s, e): &(u32, u32)| after(seg.end, *s) && !after(seg.end, *e);
                if seg.state != State::Held && held_blocks.iter().any(inside) {
                    mark(seg);
                    seg.state = State::Held;
                }
            }
        }
        if count == 0 {
            return (0, 0);
        }
        self.limit = (self.limit + count).max(self.before).min(MOST);
        self.before = 0;
        if newest_at.is_some() || newest_seq.is_some() {
            for seg in &mut self.segments {
                if after(seg.end, self.went) {
                    break;
                }
                if let State::Sent { at, seq } = seg.state {
                    let late = newest_at.is_some_and(|n| n.since(at) > ORDER);
                    let reordered = newest_seq.is_some_and(|n| n.saturating_sub(seq) >= REORDER);
                    if late || reordered {
                        seg.state = State::Waits;
                        seg.again = true;
                    }
                }
            }
        }
        let pause = now.since(self.moved);
        self.moved = now;
        (pause, arrived)
    }

    fn send(&mut self, now: Time, due: &mut Vec<Ipv6Packet>) -> u32 {
        let returned = !self.present;
        self.present = true;

        let mut last: Option<Time> = None;
        let mut on_way = 0usize;
        let forgotten = now.since(self.moved) >= FORGOTTEN;
        for seg in &mut self.segments {
            if after(seg.end, self.went) {
                break;
            }
            match seg.state {
                State::Sent { at, .. } => {
                    last = last.max(Some(at));
                    on_way += 1;
                }
                State::Held if forgotten => {
                    seg.state = State::Waits;
                }
                _ => {}
            }
        }

        if last.is_some_and(|l| now.since(l.max(self.moved)) >= ANSWER) {
            if returned {
                self.before = self.before.max(self.limit);
                self.limit = if self.ready && !forgotten {
                    RESUME.min(self.before.max(FEWEST))
                } else {
                    FEWEST
                };
            } else {
                self.before = (self.before.max(self.limit) / 2).max(FEWEST);
                self.limit = FEWEST;
            }
            for seg in &mut self.segments {
                if after(seg.end, self.went) {
                    break;
                }
                if matches!(seg.state, State::Sent { .. }) {
                    seg.state = State::Waits;
                    seg.again = true;
                }
            }
            on_way = 0;
        }

        let mut free = self.limit.saturating_sub(on_way);
        let mut again = 0u32;
        for seg in &mut self.segments {
            if free == 0 || (!seg.again && self.ready && after(seg.end, self.edge)) {
                break;
            }
            if seg.state == State::Waits {
                self.tx_seq = self.tx_seq.wrapping_add(1);
                seg.state = State::Sent {
                    at: now,
                    seq: self.tx_seq,
                };
                again += u32::from(seg.again);
                if after(seg.end, self.went) {
                    self.went = seg.end;
                }
                due.push(seg.packet.clone());
                free -= 1;
            }
        }
        // RFC 9293 Zero-Window Probe: if peer closed rwnd and dropped the window-update ACK,
        // periodically send a 0-byte ACK at went-1 so peer immediately replies with its current rwnd.
        if on_way == 0
            && free == self.limit
            && self.zero_window_stalled()
            && now.since(self.active) >= PERSIST
        {
            due.push(tcp::probe_to_peer(
                &self.template,
                self.host,
                self.device,
                self.went.wrapping_sub(1),
                self.has,
                self.window(),
            ));
        }
        again
    }
}
