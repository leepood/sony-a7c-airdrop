//! AWDL link thread bridging Broadcom `Radio` and `awdl0` IPv6 `Tunnel` via `owly-awdl`,
//! with GRKit's AWDL-aware TCP split-proxy `Relay` and Broadcom TX rate `Tuner`.

use crate::{
    radio::Radio,
    relay::{self, Relay},
    sys::check,
    tune::{Rate, Tuner},
    tunnel::{Tunnel, TunnelKind},
};
use anyhow::{ensure, Result};
use owly_awdl::{
    Action, Channel, Config, Frame, Input, Ipv6Packet, MacAddr, Node, Presence, RadioConstraints,
    Time, UNICAST_QUEUE,
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{
        atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release, SeqCst}},
        Arc, Mutex, PoisonError,
    },
    thread::JoinHandle,
    time::Instant,
};

const HOLD: u64 = 2_000_000;
const RETRY: u64 = 200;
const LOOK: u64 = 200_000;
const ECHO: u64 = 20_000;
const ECHO_ID: u16 = 0x4137; // "A7"
const NOTE: u64 = 1_000_000;
const BURST: usize = 96;

#[derive(Clone, Debug)]
pub struct PeerSnapshot {
    pub mac: MacAddr,
    pub name: String,
    pub devclass: u8,
    pub valid: bool,
    pub slots_on_ch: Option<usize>,
    pub channels: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    end: AtomicBool,
    heard_any: AtomicBool,
    peers: Mutex<Vec<MacAddr>>,
    snapshots: Mutex<Vec<PeerSnapshot>>,
    awake: Mutex<Option<MacAddr>>,
    report: Mutex<String>,
}

pub struct Link {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    index: u32,
    own: MacAddr,
}

impl Link {
    pub fn open(
        iface: &str,
        channel: u8,
        camera_name: &str,
        tunnel_kind: TunnelKind,
    ) -> Result<Self> {
        let mut radio = Radio::open(iface, channel)?;
        // On 5 GHz keep Broadcom auto-rate (preserves 802.11n HT + SGI + A-MPDU).
        // On 2.4 GHz start at 54M so Broadcom doesn't collapse to 1 Mbps during handshake.
        let initial_rate = if channel <= 14 {
            radio.set_rate(Rate::Legacy(54));
            Rate::Legacy(54)
        } else {
            Rate::Auto
        };
        let own = radio.own();
        let ch = radio.channel();
        let tunnel = Tunnel::open(tunnel_kind, own)?;
        let index = tunnel.index();
        let constraints = RadioConstraints {
            channel: Channel(ch),
            presence: Presence::Fixed,
        };
        let config = Config::new(own, camera_name, constraints);
        let shared = Arc::new(Shared::default());

        let mut work = Work {
            node: Node::new(config, Time(1)),
            start: Instant::now(),
            timer: Time(1),
            radio,
            tunnel,
            waiting: VecDeque::with_capacity(64),
            waiting_tmp: VecDeque::with_capacity(64),
            rx_buf: Vec::with_capacity(2048),
            actions_buf: Vec::with_capacity(16),
            host_pkts: Vec::with_capacity(4),
            dev_pkts: Vec::with_capacity(32),
            relay: Relay::default(),
            tuner: Tuner::new(ch, initial_rate),
            lost: 0,
            heard: HashMap::new(),
            noted: Time(1),
            echoed: Time(1),
            echoes: [0; 2],
            shared: Arc::clone(&shared),
        };

        let thread = std::thread::Builder::new()
            .name("awdl-link".into())
            .stack_size(256 * 1024)
            .spawn(move || {
            let result = work.run();
            work.radio.set_rate(Rate::Auto);
            let stats = work.node.stats();
            let [refused, refused_rates] = work.radio.refused();
            let slots: Vec<String> = work
                .node
                .peers()
                .filter_map(|p| p.sequence.map(|s| format!("{}/16", s.count(ch))))
                .collect();
            let mut rep = format!(
                "ch {ch} | tx_act={} tx_uni={} rx_act={} rx_data={} | act_refused={} rate_refused={} lost={} | slots=[{}] | {} | {} | echo={}/{} | res={result:?}",
                stats.tx_action,
                stats.tx_unicast,
                stats.rx_action,
                stats.rx_data,
                refused,
                refused_rates,
                work.lost,
                slots.join(", "),
                work.relay.report(),
                work.tuner.report(),
                work.echoes[0],
                work.echoes[1],
            );
            for (mac, h) in &work.heard {
                rep.push_str(&format!("\n  peer {mac}: {}", h.report(ch)));
            }
            *lock(&work.shared.report) = rep;
        })?;

        Ok(Self {
            shared,
            thread: Some(thread),
            index,
            own,
        })
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn own(&self) -> MacAddr {
        self.own
    }

    pub fn peers(&self) -> Result<Vec<MacAddr>> {
        let running = self
            .thread
            .as_ref()
            .is_some_and(|t| !t.is_finished());
        ensure!(running, "AWDL link thread ended unexpectedly");
        Ok(lock(&self.shared.peers).clone())
    }

    pub fn snapshots(&self) -> Vec<PeerSnapshot> {
        lock(&self.shared.snapshots).clone()
    }

    pub fn has_heard_any(&self) -> bool {
        self.shared.heard_any.load(Acquire)
    }

    pub fn keep_awake(&self, device: MacAddr) {
        *lock(&self.shared.awake) = Some(device);
    }

    pub fn close(mut self) -> String {
        self.end();
        lock(&self.shared.report).clone()
    }

    fn end(&mut self) {
        self.shared.end.store(true, SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.end();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Heard {
    first: Time,
    last: Time,
    name: String,
    class: u8,
    valid: bool,
    slots: Option<(usize, usize)>,
    channels: Vec<u8>,
}

impl Heard {
    fn report(&self, channel: u8) -> String {
        let sec = |t: Time| t.0 as f32 / 1e6;
        format!(
            "\"{}\" class {}{}, {:.1}..{:.1}s, slots(ch{}): {:?}, seq={:?}",
            self.name,
            self.class,
            if self.valid { "" } else { " (invalid)" },
            sec(self.first),
            sec(self.last),
            channel,
            self.slots,
            self.channels
        )
    }
}

const GUARD_US: u64 = 2_500;

fn peer_present(node: &Node, device: MacAddr, now: Time) -> bool {
    let stays = |t| node.send_wait(device, t) == Some(0);
    stays(now) && stays(now.plus(GUARD_US))
}

struct Work {
    node: Node,
    start: Instant,
    timer: Time,
    radio: Radio,
    tunnel: Tunnel,
    waiting: VecDeque<(Time, Frame)>,
    waiting_tmp: VecDeque<(Time, Frame)>,
    rx_buf: Vec<u8>,
    actions_buf: Vec<Action>,
    host_pkts: Vec<Ipv6Packet>,
    dev_pkts: Vec<Ipv6Packet>,
    relay: Relay,
    tuner: Tuner,
    lost: u32,
    heard: HashMap<MacAddr, Heard>,
    noted: Time,
    echoed: Time,
    echoes: [u32; 2],
    shared: Arc<Shared>,
}

impl Work {
    fn now(&self) -> Time {
        Time(self.start.elapsed().as_micros() as u64 + 1)
    }

    fn run(&mut self) -> io::Result<()> {
        self.node_input(Input::Timer(self.now()));
        while !self.shared.end.load(SeqCst) {
            self.wait()?;
            self.radio.poll_setter();
            for _ in 0..BURST {
                let mut rx = std::mem::take(&mut self.rx_buf);
                let got = self.radio.action_into(&mut rx)?;
                if got {
                    self.received(&rx);
                }
                self.rx_buf = rx;
                if !got {
                    break;
                }
            }
            for _ in 0..BURST {
                let mut rx = std::mem::take(&mut self.rx_buf);
                let got = self.radio.frame_into(&mut rx)?;
                if got {
                    self.received(&rx);
                }
                self.rx_buf = rx;
                if !got {
                    break;
                }
            }
            for _ in 0..BURST {
                if !self.takes_packets() {
                    break;
                }
                let Some(packet) = self.tunnel.receive()? else {
                    break;
                };
                let now = self.now();
                if let Some(packet) = self.relay.host_sent(now, packet) {
                    self.node_input(Input::Outbound { now, packet });
                }
            }
            let now = self.now();
            if now >= self.timer {
                self.node_input(Input::Timer(now));
            }
            self.send_waiting();
            self.relay_data();
            self.echo();
            if now.since(self.noted) >= NOTE {
                self.noted = now;
                self.note();
            }
        }
        Ok(())
    }

    fn note(&mut self) {
        let ch = self.radio.channel();
        let mut snaps = Vec::new();
        for peer in self.node.peers() {
            let h = self.heard.entry(peer.mac).or_insert_with(|| Heard {
                first: peer.last_seen,
                last: peer.last_seen,
                name: String::new(),
                class: 0,
                valid: false,
                slots: None,
                channels: Vec::new(),
            });
            h.last = peer.last_seen;
            h.name.clone_from(&peer.name);
            h.class = peer.devclass;
            h.valid |= peer.valid;
            let slots_on_ch = peer.sequence.as_ref().map(|s| s.count(ch));
            if let Some(count) = slots_on_ch {
                let (lo, hi) = h.slots.unwrap_or((count, count));
                h.slots = Some((lo.min(count), hi.max(count)));
                h.channels = peer
                    .sequence
                    .as_ref()
                    .map(|s| s.channels().to_vec())
                    .unwrap_or_default();
            }
            snaps.push(PeerSnapshot {
                mac: peer.mac,
                name: peer.name.clone(),
                devclass: peer.devclass,
                valid: peer.valid,
                slots_on_ch,
                channels: h.channels.clone(),
            });
        }
        *lock(&self.shared.snapshots) = snaps;
    }

    fn relay_data(&mut self) {
        let mut host_pkts = std::mem::take(&mut self.host_pkts);
        self.relay.for_host_into(&mut host_pkts);
        for packet in host_pkts.drain(..) {
            self.tunnel.deliver(&packet);
        }
        self.host_pkts = host_pkts;

        let now = self.now();
        let busy = self.relay.busy_with();
        let here = busy.is_some_and(|d| peer_present(&self.node, d, now));
        let mut dev_pkts = std::mem::take(&mut self.dev_pkts);
        {
            let node = &self.node;
            let waiting = &self.waiting;
            let there = |device| {
                peer_present(node, device, now) && !waiting.iter().any(|(_, f)| f.to == device)
            };
            self.relay
                .for_devices_into(now, self.radio.own(), there, &mut dev_pkts);
        }
        for packet in dev_pkts.drain(..) {
            self.node_input(Input::Outbound { now, packet });
        }
        self.dev_pkts = dev_pkts;

        let bytes = self.relay.arrived();
        let in_flight = self.relay.in_flight_bytes();
        if let Some(rate) = self.tuner.look(now, bytes, in_flight, here, busy.is_some()) {
            self.radio.set_rate(rate);
        }
    }

    fn echo(&mut self) {
        let (device, now) = (*lock(&self.shared.awake), self.now());
        let Some(device) = device.filter(|d| peer_present(&self.node, *d, now)) else {
            return;
        };
        let busy = !self.waiting.is_empty() || self.relay.busy_with().is_some();
        if busy || now.since(self.echoed) < ECHO {
            return;
        }
        self.echoed = now;
        self.echoes[0] += 1;
        let seq = self.echoes[0] as u16;
        let pkt = Ipv6Packet::echo_request(self.radio.own(), device, ECHO_ID, seq, b"A7C");
        self.node_input(Input::Outbound { now, packet: pkt });
    }

    fn wait(&self) -> io::Result<()> {
        let now = self.now();
        let mut wait_us = self.timer.since(now).min(LOOK);
        for (_, frame) in &self.waiting {
            let w = self.node.send_wait(frame.to, now).unwrap_or(0);
            wait_us = wait_us.min(w.max(RETRY));
        }
        if let Some(w) = self.relay.next_wake(
            now,
            |device| self.node.send_wait(device, now),
            |device| peer_present(&self.node, device, now),
        ) {
            wait_us = wait_us.min(w);
        }
        if let Some(device) = *lock(&self.shared.awake) {
            let w = self.node.send_wait(device, now).unwrap_or(LOOK);
            wait_us = wait_us.min(w.max(ECHO));
        }
        let mk = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let [s0, s1] = self.radio.sockets();
        let mut fds = [mk(s0), mk(s1), mk(self.tunnel.poll_fd())];
        let count = 2 + usize::from(self.takes_packets());
        // SAFETY: timespec is POD.
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        ts.tv_sec = (wait_us / 1_000_000) as _;
        ts.tv_nsec = ((wait_us % 1_000_000) * 1000) as _;
        // SAFETY: fds has `count` valid entries.
        let rc = unsafe { libc::ppoll(fds.as_mut_ptr(), count as _, &ts, std::ptr::null()) };
        match check(rc.into()) {
            Err(e) if e.kind() != io::ErrorKind::Interrupted => Err(e),
            _ => Ok(()),
        }
    }

    fn takes_packets(&self) -> bool {
        self.node.backlog() + self.waiting.len() < UNICAST_QUEUE
    }

    fn received(&mut self, bytes: &[u8]) {
        let rx_time = self.now();
        self.node_input(Input::Frame {
            rx_time,
            rssi: None,
            bytes,
        });
    }

    fn node_input(&mut self, input: Input) {
        let mut actions = std::mem::take(&mut self.actions_buf);
        actions.clear();
        actions.extend(self.node.handle(input));
        if !self.shared.heard_any.load(Relaxed) && self.node.peers().next().is_some() {
            self.shared.heard_any.store(true, Release);
        }
        for action in actions.drain(..) {
            match action {
                Action::Transmit { at, frame } => self.transmit(at, frame),
                Action::ArmTimer(at) => self.timer = at,
                Action::Deliver(pkt) if pkt.is_echo_reply(ECHO_ID) => self.echoes[1] += 1,
                Action::Deliver(pkt) if pkt.is_echo_reply(relay::ECHO) => {}
                Action::Deliver(pkt) => {
                    if let Some(pkt) = self.relay.device_sent(self.now(), pkt) {
                        self.tunnel.deliver(&pkt);
                    }
                }
                Action::PeerUp(_) | Action::PeerDown(_) => {
                    self.shared.heard_any.store(true, Release);
                    let valid: Vec<MacAddr> = self
                        .node
                        .peers()
                        .filter(|p| p.valid)
                        .map(|p| p.mac)
                        .collect();
                    *lock(&self.shared.peers) = valid;
                }
            }
        }
        self.actions_buf = actions;
    }

    fn transmit(&mut self, at: Time, frame: Frame) {
        let has_pending = !frame.is_action() && self.waiting.iter().any(|(_, f)| f.to == frame.to);
        if has_pending || !self.sent(&frame) {
            self.waiting.push_back((at, frame));
        }
    }

    fn sent(&mut self, frame: &Frame) -> bool {
        match self.radio.send(frame) {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EAGAIN | libc::ENOBUFS | libc::EINTR)
                ) =>
            {
                false
            }
            Err(err) => {
                self.lost += 1;
                if self.lost <= 5 {
                    eprintln!(
                        "[link] frame send error (#{}, len={}, action={}): {err} (errno={:?})",
                        self.lost,
                        frame.bytes.len(),
                        frame.is_action(),
                        err.raw_os_error(),
                    );
                }
                true
            }
            Ok(()) => true,
        }
    }

    fn send_waiting(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        let (now, mut full) = (self.now(), false);
        std::mem::swap(&mut self.waiting, &mut self.waiting_tmp);
        self.waiting.clear();
        while let Some((at, frame)) = self.waiting_tmp.pop_front() {
            match self.node.send_wait(frame.to, now) {
                Some(w) if now.since(at) <= HOLD => {
                    if w != 0 || full || !self.sent(&frame) {
                        full |= w == 0;
                        self.waiting.push_back((at, frame));
                    }
                }
                _ => self.lost += 1,
            }
        }
    }
}
