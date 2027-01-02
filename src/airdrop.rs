//! AirDrop `/Discover`, `/Ask`, and `/Upload` protocol driver over AWDL link
//! with automatic channel selection (149 -> 44 -> 6) and streaming transfer support.

use crate::{
    archive::{self, StreamEntry},
    link::{Link, PeerSnapshot},
    sys, tls,
    tunnel::TunnelKind,
    wake::Wake,
    wifi::{self, LastTarget, WifiSession},
};
use anyhow::{bail, ensure, Context, Result};
use owly_airdrop::proto::{
    archive::compress::Compressor,
    http,
    messages::{AskFile, AskRequest, Offer},
    plist,
    sender::{
        discover_request, parse_discover_response, uti, Action, Config, Outcome, ResponseReader,
        Transfer,
    },
};
use owly_awdl::MacAddr;
use std::{
    collections::{HashMap, HashSet},
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, SocketAddrV6},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

const AIRDROP_PORT: u16 = 8770;
const TICK: Duration = Duration::from_millis(200);
/// Fast /Discover timeout so devices waking up from BLE retry quickly (~4.3s for attempt #2).
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TRIES: u32 = 3;
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(120);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_SNIFF_FIRST_CH: Duration = Duration::from_millis(3500);
const AUTO_SNIFF_NEXT_CH: Duration = Duration::from_millis(2500);
const SNIFF_POLL: Duration = Duration::from_millis(50);
const MAX_CONCURRENT_DISCOVER: usize = 4;
/// Rotate candidate channel quickly when 0 active peers are heard on the current channel.
pub const AUTO_ROTATE_EMPTY: Duration = Duration::from_secs(6);
/// When valid AWDL peers ARE actively heard on the current channel, allow multiple /Discover retries
/// before rotating away (Mac/iPhone waking from BLE often answer on attempt #2 around t=5..8s).
pub const AUTO_ROTATE_WITH_PEERS: Duration = Duration::from_secs(16);
const UPLOAD_BUF_CAP: usize = 64 * 1024;
const TLS_RECORD_CHUNK: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelMode {
    Auto,
    Fixed(u8),
}

pub struct Options {
    pub iface: String,
    pub channel: ChannelMode,
    pub manage_wifi: bool,
    pub camera_name: String,
    pub tunnel: TunnelKind,
    pub ble_wake: bool,
    pub bt_port: String,
    pub search_secs: u64,
}

#[derive(Clone, Debug)]
pub struct DiscoveredDevice {
    pub mac: MacAddr,
    pub name: String,
}

pub fn peer_addr(link: &Link, mac: MacAddr) -> SocketAddr {
    SocketAddrV6::new(mac.link_local(), AIRDROP_PORT, 0, link.index()).into()
}

/// Returns true for supported camera video formats.
pub fn is_video_name(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "mts" | "m2ts")
}

/// UTI mapping extending `owly_airdrop::proto::sender::uti` with Sony photo & video formats.
fn airdrop_uti(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "arw" => "com.sony.arw-raw-image",
        "hif" | "heic" => "public.heif",
        "dng" => "com.adobe.raw-image",
        "mp4" | "m4v" => "public.mpeg-4",
        "mov" => "com.apple.quicktime-movie",
        "mts" | "m2ts" => "public.mpeg-2-transport-stream",
        _ => uti(name, false),
    }
}

/// Run `/Discover` and close the TLS stream immediately (Apple `sharingd` expects a fresh
/// TLS connection for `/Ask` -> `/Upload`).
pub fn query_discover_cancellable(
    addr: SocketAddr,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<String> {
    let mut stream = tls::open_cancellable(addr, DISCOVER_TIMEOUT, &mut is_cancelled)?;
    stream.sock.set_read_timeout(Some(TICK))?;
    write_tls_cancellable(&mut stream, &discover_request(), &mut is_cancelled)?;
    let mut reader = ResponseReader::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + DISCOVER_TIMEOUT;
    let resp = loop {
        ensure!(!is_cancelled(), "已取消");
        ensure!(
            Instant::now() < deadline,
            "Discover response timed out after {}s",
            DISCOVER_TIMEOUT.as_secs()
        );
        match stream.read(&mut buf) {
            Ok(0) => break reader.receive_eof()?,
            Ok(n) => {
                if let Some(done) = reader.receive(&buf[..n])? {
                    break done;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    };
    let parsed = parse_discover_response(&resp).context("missing Discover response fields")?;
    let trimmed = parsed.computer_name.trim();
    let name = if trimmed.is_empty() {
        "Apple Device"
    } else {
        trimmed
    };
    Ok(name.to_string())
}

fn backoff_duration(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::from_millis(300),
        2 => Duration::from_secs(1),
        3 => Duration::from_secs(3),
        _ => Duration::from_secs(10),
    }
}

pub type DiscoverResult = (MacAddr, Result<String>, Duration);

/// Concurrency-capped, exponential-backoff `/Discover` scheduler shared by CLI and daemon.
pub struct DiscoverPool {
    tx: mpsc::Sender<DiscoverResult>,
    rx: mpsc::Receiver<DiscoverResult>,
    stop: Arc<AtomicBool>,
    in_flight: HashSet<MacAddr>,
    discovered: HashSet<MacAddr>,
    backoff: HashMap<MacAddr, (u32, Instant)>,
}

impl Drop for DiscoverPool {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl DiscoverPool {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            stop: Arc::new(AtomicBool::new(false)),
            in_flight: HashSet::new(),
            discovered: HashSet::new(),
            backoff: HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.tx = tx;
        self.rx = rx;
        self.stop = Arc::new(AtomicBool::new(false));
        self.in_flight.clear();
        self.discovered.clear();
        self.backoff.clear();
    }

    /// Schedule `/Discover` probes for eligible valid peers (max `MAX_CONCURRENT_DISCOVER` in flight).
    pub fn schedule(&mut self, link: &Link, peers: &[MacAddr]) {
        self.schedule_prioritized(link, peers, &[], None, false);
    }

    /// Priority-aware `/Discover` scheduler: probes the remembered target (by MAC, AWDL name,
    /// then device class) FIRST. When `focused_only` is true, avoids wasting airtime/TLS slots
    /// on unrelated devices (e.g. Macs) while waiting for the remembered receiver.
    pub fn schedule_prioritized(
        &mut self,
        link: &Link,
        peers: &[MacAddr],
        snaps: &[PeerSnapshot],
        pref: Option<&LastTarget>,
        focused_only: bool,
    ) {
        let now = Instant::now();
        let rank_of = |mac: MacAddr| -> u8 {
            let Some(p) = pref else { return 3; };
            if p.mac == Some(mac) {
                return 0;
            }
            if let Some(s) = snaps.iter().find(|s| s.mac == mac) {
                if !p.awdl_name.is_empty() && s.name == p.awdl_name {
                    return 1;
                }
                if !p.name.is_empty() && !s.name.is_empty() && s.name.eq_ignore_ascii_case(&p.name) {
                    return 1;
                }
                if p.devclass != 0 && s.devclass == p.devclass {
                    return 2;
                }
            }
            3
        };

        let mut ranked: Vec<(u8, MacAddr)> = peers.iter().map(|&m| (rank_of(m), m)).collect();
        ranked.sort_by_key(|&(r, _)| r);

        let has_direct_match = ranked.iter().any(|&(r, _)| r <= 1);
        let has_class_match = ranked.iter().any(|&(r, _)| r <= 2);

        for (rank, mac) in ranked {
            if self.in_flight.len() >= MAX_CONCURRENT_DISCOVER {
                break;
            }
            if focused_only && pref.is_some() {
                if has_direct_match && rank > 1 {
                    break;
                }
                if !has_direct_match && has_class_match && rank > 2 {
                    break;
                }
            }
            if self.discovered.contains(&mac) || self.in_flight.contains(&mac) {
                continue;
            }
            if let Some(&(_, next_try)) = self.backoff.get(&mac) {
                if now < next_try {
                    continue;
                }
            }
            self.in_flight.insert(mac);
            eprintln!("[airdrop] AWDL peer valid: {mac} (prio={rank}) — querying /Discover...");
            let addr = peer_addr(link, mac);
            let tx = self.tx.clone();
            let stop = Arc::clone(&self.stop);
            let spawned = std::thread::Builder::new()
                .name("discover".into())
                .stack_size(256 * 1024)
                .spawn(move || {
                    let t0 = Instant::now();
                    let res = query_discover_cancellable(addr, || {
                        stop.load(Ordering::Relaxed) || crate::shutdown_requested()
                    });
                    let dt = t0.elapsed();
                    let _ = tx.send((mac, res, dt));
                });
            if spawned.is_err() {
                self.in_flight.remove(&mac);
            }
        }
    }

    /// Drain all completed `/Discover` probes currently available.
    pub fn drain_ready(&mut self) -> Vec<DiscoverResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            self.record_outcome(&item);
            out.push(item);
        }
        out
    }

    /// Wait up to `timeout` for at least one result, then drain any additional queued results.
    pub fn recv_batch(&mut self, timeout: Duration) -> Vec<DiscoverResult> {
        let mut out = Vec::new();
        if let Ok(first) = self.rx.recv_timeout(timeout) {
            self.record_outcome(&first);
            out.push(first);
            while let Ok(item) = self.rx.try_recv() {
                self.record_outcome(&item);
                out.push(item);
            }
        }
        out
    }

    fn record_outcome(&mut self, item: &DiscoverResult) {
        let (mac, res, _) = item;
        self.in_flight.remove(mac);
        match res {
            Ok(_) => {
                self.discovered.insert(*mac);
                self.backoff.remove(mac);
            }
            Err(_) => {
                let fails = self.backoff.get(mac).map_or(0, |&(f, _)| f).saturating_add(1);
                let next_try = Instant::now() + backoff_duration(fails);
                self.backoff.insert(*mac, (fails, next_try));
            }
        }
    }
}

/// Active AWDL session owning optional `WifiSession`, `Wake`, and `Link`.
pub struct ActiveSession {
    pub _wifi: Option<WifiSession>,
    pub wake: Option<Wake>,
    pub link: Link,
    pub channel: u8,
}

impl ActiveSession {
    pub fn open(
        opts: &Options,
        mut on_status: impl FnMut(&str),
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<Self> {
        ensure!(!is_cancelled(), "已取消");

        // Start BLE wake BEFORE Wi-Fi bring-up so nearby iPhones wake in parallel with R_WLAN startup!
        let wake = opts.ble_wake.then(|| Wake::start(Some(&opts.bt_port)));

        let wifi = if opts.manage_wifi {
            on_status("正在开启 Wi-Fi...");
            Some(WifiSession::ensure_up(&opts.iface)?)
        } else {
            None
        };

        ensure!(!is_cancelled(), "已取消");

        match opts.channel {
            ChannelMode::Fixed(ch) => {
                if let Some(ref w) = wifi {
                    on_status(&format!("配置信道 {ch}..."));
                    w.configure_awdl_channel(ch)?;
                }
                ensure!(!is_cancelled(), "已取消");
                let link = Link::open(&opts.iface, ch, &opts.camera_name, opts.tunnel)?;
                Ok(Self {
                    _wifi: wifi,
                    wake,
                    link,
                    channel: ch,
                })
            }
            ChannelMode::Auto if wifi.is_none() => {
                // Without manage_wifi we cannot retune wlan0, so stay on the top candidate channel.
                let ch = wifi::auto_channel_order()[0];
                eprintln!("[airdrop] --no-wifi-manage with auto channel: opening link on ch {ch}");
                let link = Link::open(&opts.iface, ch, &opts.camera_name, opts.tunnel)?;
                Ok(Self {
                    _wifi: wifi,
                    wake,
                    link,
                    channel: ch,
                })
            }
            ChannelMode::Auto => {
                let candidates = wifi::auto_channel_order();
                let last_idx = candidates.len() - 1;
                for (idx, ch) in candidates.iter().copied().enumerate() {
                    ensure!(!is_cancelled(), "已取消");
                    let band = if ch > 14 { "5G" } else { "2.4G" };
                    on_status(&format!("自动搜索 {band} (信道 {ch})..."));
                    if let Some(ref w) = wifi {
                        if let Err(err) = w.configure_awdl_channel(ch) {
                            eprintln!("[airdrop] auto-ch {ch} configure failed: {err:#}");
                            if idx < last_idx {
                                continue;
                            }
                            return Err(err);
                        }
                    }
                    ensure!(!is_cancelled(), "已取消");
                    let link = match Link::open(&opts.iface, ch, &opts.camera_name, opts.tunnel) {
                        Ok(l) => l,
                        Err(err) => {
                            eprintln!("[airdrop] auto-ch {ch} Link::open failed: {err:#}");
                            if idx < last_idx {
                                continue;
                            }
                            return Err(err);
                        }
                    };
                    if idx == last_idx {
                        eprintln!("[airdrop] auto-ch staying on fallback channel {ch}");
                        return Ok(Self {
                            _wifi: wifi,
                            wake,
                            link,
                            channel: ch,
                        });
                    }
                    let t0 = Instant::now();
                    let sniff_budget = if idx == 0 {
                        AUTO_SNIFF_FIRST_CH
                    } else {
                        AUTO_SNIFF_NEXT_CH
                    };
                    let mut heard_peer = false;
                    while t0.elapsed() < sniff_budget {
                        if is_cancelled() {
                            let _ = link.close();
                            bail!("已取消");
                        }
                        if link.has_heard_any() {
                            heard_peer = true;
                            break;
                        }
                        let valid = link.peers().unwrap_or_default();
                        if !valid.is_empty() {
                            heard_peer = true;
                            break;
                        }
                        std::thread::sleep(SNIFF_POLL);
                    }
                    if heard_peer {
                        eprintln!(
                            "[airdrop] auto-ch locked onto channel {ch} in {:.2}s!",
                            t0.elapsed().as_secs_f32()
                        );
                        // Do NOT persist cached channel until /Discover actually succeeds!
                        return Ok(Self {
                            _wifi: wifi,
                            wake,
                            link,
                            channel: ch,
                        });
                    }
                    eprintln!(
                        "[airdrop] auto-ch: no Apple AWDL peer on ch {ch} after {:.1}s, trying next...",
                        t0.elapsed().as_secs_f32()
                    );
                    let _ = link.close();
                }
                unreachable!()
            }
        }
    }

    pub fn rotate_budget(&self) -> Duration {
        let has_active_on_ch = self
            .link
            .snapshots()
            .iter()
            .any(|s| s.valid && s.slots_on_ch.is_some_and(|n| n > 0));
        if has_active_on_ch || !self.link.peers().unwrap_or_default().is_empty() {
            AUTO_ROTATE_WITH_PEERS
        } else {
            AUTO_ROTATE_EMPTY
        }
    }

    pub fn next_auto_channel(&self, candidates: &[u8]) -> u8 {
        let cur_pos = candidates
            .iter()
            .position(|&c| c == self.channel)
            .unwrap_or(0);
        candidates[(cur_pos + 1) % candidates.len()]
    }

    /// Close current `Link`, retune `wlan0` to `next_ch`, and reopen `Link` without restarting `R_WLAN` or `Wake`.
    pub fn into_channel(self, opts: &Options, next_ch: u8) -> Result<Self> {
        let ActiveSession {
            _wifi,
            wake,
            link,
            channel: old_ch,
        } = self;
        let rep = link.close();
        eprintln!("[airdrop] Rotating channel {old_ch} -> {next_ch} (prev: {rep})");
        if let Some(ref w) = _wifi {
            w.configure_awdl_channel(next_ch)?;
        }
        let new_link = Link::open(&opts.iface, next_ch, &opts.camera_name, opts.tunnel)?;
        Ok(Self {
            _wifi,
            wake,
            link: new_link,
            channel: next_ch,
        })
    }

    /// If we discovered `target_mac` while on 2.4 GHz ch 6 and its AWDL channel sequence advertises
    /// a 5 GHz channel (149 or 44), retune to 5 GHz before `/Ask`+`/Upload` for 5-7x faster transfer.
    pub fn maybe_upgrade_to_5g(
        self,
        opts: &Options,
        target_mac: MacAddr,
        mut on_status: impl FnMut(&str),
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<Self> {
        if opts.channel != ChannelMode::Auto || !opts.manage_wifi || self.channel != 6 {
            return Ok(self);
        }
        let snaps = self.link.snapshots();
        let Some(snap) = snaps.iter().find(|s| s.mac == target_mac) else {
            return Ok(self);
        };
        let c149 = snap.channels.iter().filter(|&&c| c == 149).count();
        let c44 = snap.channels.iter().filter(|&&c| c == 44).count();
        let best_5g = if c149 >= 2 && c149 >= c44 {
            149u8
        } else if c44 >= 2 {
            44u8
        } else {
            return Ok(self);
        };

        ensure!(!is_cancelled(), "已取消");
        eprintln!(
            "[airdrop] Peer {target_mac} found on ch 6 advertises 5G ch {best_5g} (slots: ch149={c149}, ch44={c44}) — upgrading..."
        );
        on_status(&format!("切换 5G 高速信道 {best_5g}..."));
        if let Some(ref w) = self.wake {
            w.hold();
        }
        let ActiveSession {
            _wifi,
            wake,
            link,
            channel: old_ch,
        } = self;
        let rep = link.close();
        eprintln!("[airdrop] Rotating channel {old_ch} -> {best_5g} (prev: {rep})");

        let try_5g = (|| -> Result<Link> {
            if let Some(ref w) = _wifi {
                w.configure_awdl_channel(best_5g)?;
            }
            Link::open(&opts.iface, best_5g, &opts.camera_name, opts.tunnel)
        })();

        let budget = Duration::from_millis(3500);
        match try_5g {
            Ok(link_5g) => {
                let upgraded = Self {
                    _wifi,
                    wake,
                    link: link_5g,
                    channel: best_5g,
                };
                upgraded.link.keep_awake(target_mac);
                let t0 = Instant::now();
                while t0.elapsed() < budget && !is_cancelled() {
                    if upgraded.link.peers().unwrap_or_default().contains(&target_mac) {
                        eprintln!(
                            "[airdrop] Upgraded ch 6 -> 5G ch {best_5g} for {target_mac} in {:.2}s!",
                            t0.elapsed().as_secs_f32()
                        );
                        wifi::save_cached_channel(best_5g);
                        return Ok(upgraded);
                    }
                    std::thread::sleep(SNIFF_POLL);
                }
                ensure!(!is_cancelled(), "已取消");
                eprintln!(
                    "[airdrop] 5G ch {best_5g} did not see {target_mac} within {:.1}s; falling back to ch 6",
                    t0.elapsed().as_secs_f32()
                );
                on_status("回退 2.4G 信道 6...");
                let fallback = upgraded.into_channel(opts, 6)?;
                fallback.link.keep_awake(target_mac);
                let t1 = Instant::now();
                while t1.elapsed() < budget && !is_cancelled() {
                    if fallback.link.peers().unwrap_or_default().contains(&target_mac) {
                        break;
                    }
                    std::thread::sleep(SNIFF_POLL);
                }
                ensure!(!is_cancelled(), "已取消");
                Ok(fallback)
            }
            Err(err) => {
                eprintln!(
                    "[airdrop] 5G ch {best_5g} setup failed ({err:#}); falling back to ch 6"
                );
                on_status("回退 2.4G 信道 6...");
                if let Some(ref w) = _wifi {
                    w.configure_awdl_channel(6)?;
                }
                let link_6 = Link::open(&opts.iface, 6, &opts.camera_name, opts.tunnel)?;
                let fallback = Self {
                    _wifi,
                    wake,
                    link: link_6,
                    channel: 6,
                };
                fallback.link.keep_awake(target_mac);
                let t1 = Instant::now();
                while t1.elapsed() < budget && !is_cancelled() {
                    if fallback.link.peers().unwrap_or_default().contains(&target_mac) {
                        break;
                    }
                    std::thread::sleep(SNIFF_POLL);
                }
                ensure!(!is_cancelled(), "已取消");
                Ok(fallback)
            }
        }
    }

    pub fn close(self) -> String {
        drop(self.wake);
        let rep = self.link.close();
        drop(self._wifi);
        rep
    }
}

pub fn browse(opts: &Options) -> Result<Vec<DiscoveredDevice>> {
    let mut session = ActiveSession::open(
        opts,
        |msg| eprintln!("[airdrop] {msg}"),
        crate::shutdown_requested,
    )?;
    eprintln!(
        "[airdrop] AWDL link up on {} ch {} (MAC={}, awdl0 ifindex={}, tunnel={:?})",
        opts.iface,
        session.channel,
        session.link.own(),
        session.link.index(),
        opts.tunnel
    );

    let start = Instant::now();
    let deadline = Duration::from_secs(opts.search_secs);
    let mut pool = DiscoverPool::new();
    let mut found: Vec<DiscoveredDevice> = Vec::new();
    let candidates = wifi::auto_channel_order();
    let mut ch_started = Instant::now();
    let mut last_snap = Instant::now();

    while start.elapsed() < deadline && !crate::shutdown_requested() {
        let peers = session.link.peers()?;
        pool.schedule(&session.link, &peers);

        for (mac, res, dt) in pool.recv_batch(TICK) {
            match res {
                Ok(name) => {
                    eprintln!(
                        "[airdrop] FOUND receiver: \"{name}\" ({mac}) in {:.1}s",
                        dt.as_secs_f32()
                    );
                    wifi::save_cached_channel(session.channel);
                    if !found.iter().any(|d| d.mac == mac) {
                        found.push(DiscoveredDevice { mac, name });
                    }
                }
                Err(err) => {
                    eprintln!(
                        "[airdrop] /Discover failed for {mac} after {:.1}s: {err:#}",
                        dt.as_secs_f32()
                    );
                }
            }
        }

        if opts.channel == ChannelMode::Auto
            && opts.manage_wifi
            && found.is_empty()
            && ch_started.elapsed() >= session.rotate_budget()
            && start.elapsed() + Duration::from_secs(2) < deadline
        {
            let next_ch = session.next_auto_channel(&candidates);
            session = session.into_channel(opts, next_ch)?;
            pool.reset();
            ch_started = Instant::now();
        }

        if last_snap.elapsed() >= Duration::from_secs(5) {
            last_snap = Instant::now();
            let snaps = session.link.snapshots();
            eprintln!(
                "[airdrop] t={:.0}s ch={} | raw_peers={} valid_discovered={}",
                start.elapsed().as_secs_f32(),
                session.channel,
                snaps.len(),
                found.len()
            );
            for s in snaps {
                eprintln!(
                    "  raw peer {} name=\"{}\" class={} valid={} slots={:?} seq={:?}",
                    s.mac, s.name, s.devclass, s.valid, s.slots_on_ch, s.channels
                );
            }
        }
    }

    let report = session.close();
    eprintln!("[airdrop] Link summary:\n  {report}");
    Ok(found)
}

pub fn send_files(opts: &Options, target: &str, paths: &[PathBuf]) -> Result<()> {
    let items = archive::build_items(paths)?;
    ensure!(!items.is_empty(), "no files specified");

    let session = ActiveSession::open(
        opts,
        |msg| eprintln!("[airdrop] {msg}"),
        crate::shutdown_requested,
    )?;
    eprintln!(
        "[airdrop] AWDL link up on {} ch {} (MAC={}, awdl0 ifindex={}, tunnel={:?})",
        opts.iface,
        session.channel,
        session.link.own(),
        session.link.index(),
        opts.tunnel
    );

    let target_lower = target.to_lowercase();
    let auto_pick = target_lower == "auto";
    let mut session = Some(session);

    let chosen = find_target(&mut session, opts, &target_lower, auto_pick);
    let result = chosen.and_then(|dev| {
        if let Some(s) = session.take() {
            session = Some(s.maybe_upgrade_to_5g(
                opts,
                dev.mac,
                |msg| {
                    eprintln!("[airdrop] {msg}");
                },
                crate::shutdown_requested,
            )?);
        }
        let sess = session.as_ref().context("AWDL session closed during search")?;
        wifi::save_cached_channel(sess.channel);
        eprintln!(
            "[airdrop] Selected receiver \"{}\" ({}) — holding BLE wake & starting transfer...",
            dev.name, dev.mac
        );
        if let Some(ref w) = sess.wake {
            w.hold();
        }
        sess.link.keep_awake(dev.mac);
        let entries: Vec<StreamEntry> = items
            .iter()
            .map(|i| StreamEntry {
                name: i.name.clone(),
                size: i.size,
            })
            .collect();
        let file_icon = {
            let mut thumbs = Vec::with_capacity(3);
            for item in items.iter().take(3) {
                let head = read_cli_thumb_head(&item.path, &item.name);
                if let Some(rgb) = decode_media_thumb_rgb(&item.name, &head, item.size) {
                    thumbs.push(rgb);
                }
            }
            encode_thumbs_as_jp2(&thumbs)
        };
        let addr = peer_addr(&sess.link, dev.mac);
        let mut last_pct: u64 = 101;
        run_transfer(
            addr,
            &opts.camera_name,
            &entries,
            file_icon,
            |ev| match ev {
                TransferEvent::Asking => {
                    eprintln!("[airdrop] Sent /Ask request — please tap ACCEPT on your Apple device!");
                    Ok(())
                }
                TransferEvent::Accepted => {
                    if let Some(ref w) = sess.wake {
                        w.stop();
                    }
                    if sess.channel > 14 {
                        wifi::set_tx_power_dbm(wifi::xfer_tx_power_dbm());
                    }
                    eprintln!("[airdrop] Receiver ACCEPTED!");
                    Ok(())
                }
                TransferEvent::Progress {
                    pct,
                    done,
                    total,
                    kbps,
                    eta_secs,
                } => {
                    if pct != last_pct && (pct % 10 == 0 || pct == 100) {
                        last_pct = pct;
                        eprintln!(
                            "[airdrop] Progress: {pct}% ({done}/{total} files, {kbps:.1} KB/s, eta={eta_secs}s)"
                        );
                    }
                    Ok(())
                }
                TransferEvent::Saving => {
                    eprintln!("[airdrop] Upload drained — waiting for Apple device to save...");
                    Ok(())
                }
            },
            |emit| archive::stream_write(&items, emit),
            crate::shutdown_requested,
        )
    });

    if let Some(sess) = session {
        let report = sess.close();
        eprintln!("[airdrop] Link summary:\n  {report}");
    }
    result
}

fn find_target(
    session: &mut Option<ActiveSession>,
    opts: &Options,
    target_lower: &str,
    auto_pick: bool,
) -> Result<DiscoveredDevice> {
    let search_secs = opts.search_secs;
    let start = Instant::now();
    let deadline = Duration::from_secs(search_secs);
    let mut pool = DiscoverPool::new();
    let candidates = wifi::auto_channel_order();
    let mut ch_started = Instant::now();
    let mut heard_any_receiver = false;

    eprintln!(
        "[airdrop] Searching up to {search_secs}s for receiver (match=\"{}\")...",
        if auto_pick { "<first found>" } else { target_lower }
    );

    while start.elapsed() < deadline {
        ensure!(!crate::shutdown_requested(), "已取消");
        let sess = session.as_ref().context("AWDL session unavailable")?;
        let peers = sess.link.peers()?;
        pool.schedule(&sess.link, &peers);

        for (mac, res, dt) in pool.recv_batch(TICK) {
            match res {
                Ok(name) => {
                    heard_any_receiver = true;
                    eprintln!(
                        "[airdrop] Discovered \"{name}\" ({mac}) in {:.1}s",
                        dt.as_secs_f32()
                    );
                    if auto_pick || name.to_lowercase().contains(target_lower) {
                        return Ok(DiscoveredDevice { mac, name });
                    }
                }
                Err(err) => {
                    eprintln!(
                        "[airdrop] /Discover failed for {mac} after {:.1}s: {err:#}",
                        dt.as_secs_f32()
                    );
                }
            }
        }

        if opts.channel == ChannelMode::Auto
            && opts.manage_wifi
            && !heard_any_receiver
            && ch_started.elapsed() >= sess.rotate_budget()
            && start.elapsed() + Duration::from_secs(2) < deadline
        {
            let cur = session.take().context("AWDL session unavailable")?;
            let next_ch = cur.next_auto_channel(&candidates);
            *session = Some(cur.into_channel(opts, next_ch)?);
            pool.reset();
            ch_started = Instant::now();
        }
    }

    bail!("no matching AirDrop receiver found within {search_secs}s (make sure iPhone/Mac AirDrop is set to 'Everyone for 10 Minutes')")
}

fn read_cli_thumb_head(path: &Path, name: &str) -> Vec<u8> {
    const MAX_VIDEO_HEAD: u64 = 384 * 1024;
    if is_video_name(name) {
        if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str()))
        {
            if let Some(root) = parent.parent() {
                for cand in [
                    root.join("THMBNL").join(format!("{stem}T01.JPG")),
                    root.join("THMBNL").join(format!("{stem}T01.jpg")),
                    parent.join(format!("{stem}T01.JPG")),
                ] {
                    if let Ok(f) = std::fs::File::open(&cand) {
                        let mut buf = Vec::new();
                        if f.take(MAX_VIDEO_HEAD).read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                            return buf;
                        }
                    }
                }
            }
        }
        return Vec::new();
    }
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(65536).read_to_end(&mut buf);
    }
    buf
}

fn connect_with_retry(
    addr: SocketAddr,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<tls::Stream> {
    for attempt in 1..=CONNECT_TRIES {
        ensure!(!is_cancelled(), "已取消");
        eprintln!("[airdrop] TLS connecting to {addr} (attempt {attempt}/{CONNECT_TRIES})...");
        match tls::open_cancellable(addr, CONNECT_TIMEOUT, is_cancelled) {
            Ok(s) => return Ok(s),
            Err(err) if attempt < CONNECT_TRIES => {
                ensure!(!is_cancelled(), "已取消");
                eprintln!("[airdrop] connect attempt {attempt} failed: {err:#}");
                for _ in 0..4 {
                    if is_cancelled() {
                        bail!("已取消");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn drain_tls_cancellable(
    stream: &mut tls::Stream,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<()> {
    let mut stall_start = Instant::now();
    while stream.conn.wants_write() {
        ensure!(!is_cancelled(), "用户已取消");
        if peer_socket_broken(&stream.sock) {
            bail!("对方中断了接收连接");
        }
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => bail!("对方关闭了接收连接"),
            Ok(_) => {
                stall_start = Instant::now();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if stall_start.elapsed() >= STALL_TIMEOUT {
                    bail!("网络发送停滞超时");
                }
                let mut pfd = libc::pollfd {
                    fd: stream.sock.as_raw_fd(),
                    events: libc::POLLOUT | libc::POLLERR | libc::POLLHUP,
                    revents: 0,
                };
                // SAFETY: valid single pollfd struct.
                let rc = unsafe { libc::poll(&mut pfd, 1, 200) };
                if rc > 0
                    && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                {
                    bail!("对方中断了接收连接");
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn push_tls_cancellable(
    stream: &mut tls::Stream,
    mut data: &[u8],
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<()> {
    while !data.is_empty() {
        let take = data.len().min(TLS_RECORD_CHUNK);
        let n = stream.conn.writer().write(&data[..take])?;
        if n > 0 {
            data = &data[n..];
        }
        drain_tls_cancellable(stream, is_cancelled)?;
    }
    Ok(())
}

fn write_tls_cancellable(
    stream: &mut tls::Stream,
    data: &[u8],
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<()> {
    stream.sock.set_nonblocking(true)?;
    let res = push_tls_cancellable(stream, data, is_cancelled);
    let _ = stream.sock.set_nonblocking(false);
    res
}

fn finalization_timeout(total_len: u64) -> Duration {
    // 90s base + 5s per 64 MiB, capped at 240s, for iOS Photos finalization of large 4K videos.
    let extra_secs = (total_len / (64 * 1024 * 1024)).saturating_mul(5);
    Duration::from_secs((90 + extra_secs).min(240))
}

fn peer_socket_broken(sock: &std::net::TcpStream) -> bool {
    let fd = sock.as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLERR | libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: pfd is a valid single pollfd struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
}

pub enum TransferEvent {
    Asking,
    Accepted,
    Progress {
        pct: u64,
        done: usize,
        total: usize,
        kbps: f64,
        eta_secs: u64,
    },
    Saving,
}

/// Core AirDrop `/Ask` + `/Upload` state machine reusable by both CLI and daemon IPC.
pub fn run_transfer(
    addr: SocketAddr,
    camera_name: &str,
    entries: &[StreamEntry],
    mut file_icon: Option<Vec<u8>>,
    mut on_event: impl FnMut(TransferEvent) -> Result<()>,
    mut write_archive: impl FnMut(&mut dyn FnMut(&[u8], usize) -> Result<()>) -> Result<()>,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<()> {
    let offer = Offer::Files(
        entries
            .iter()
            .map(|e| AskFile {
                name: e.name.clone(),
                file_type: airdrop_uti(&e.name).into(),
                size: Some(e.size),
                bom_path: format!("./{}", e.name),
                is_directory: false,
            })
            .collect(),
    );

    // Always open a fresh TCP+TLS connection for /Ask -> /Upload (Apple sharingd does not run
    // /Ask on a /Discover-bound connection; same-device TLS PSK resumption accelerates handshake).
    // Use 256 KiB SO_SNDBUF (kernel allocates 512 KiB = ~2x BDP at 2.2 MB/s) to conserve 128 MiB RAM.
    let mut stream = connect_with_retry(addr, &mut is_cancelled)?;
    sys::set_send_buffer(stream.sock.as_raw_fd(), 256 * 1024);
    stream.sock.set_read_timeout(Some(TICK))?;
    stream.sock.set_write_timeout(Some(STALL_TIMEOUT))?;

    let id_bytes = random_bytes::<16>()?;
    let sender_id = hex_bytes(&random_bytes::<6>()?);
    let mut cfg = Config::new(camera_name, sender_id);
    cfg.model_name = camera_name.into();
    cfg.ask_timeout = ACCEPT_TIMEOUT;

    let total_file_bytes: u64 = entries.iter().map(|e| e.size).sum();
    let total_len = archive::total_length_entries(entries)?;
    let transfer_id = uuid_v4(id_bytes);
    let mut transfer = Transfer::new(
        &cfg,
        &transfer_id,
        &offer,
        Some((Compressor::DvZip, total_len)),
    );

    let mut deadline: Option<Instant> = None;
    let mut upload_started: Option<Instant> = None;
    let mut last_unsent: Option<u64> = None;
    let mut saving_notified = false;
    let mut timed_out = false;
    let mut asked_notified = false;
    let mut buf = [0u8; 4096];

    loop {
        while let Some(action) = transfer.poll() {
            match action {
                Action::Transmit(bytes) => {
                    if !asked_notified {
                        if let Some(icon) = file_icon.take() {
                            eprintln!("[airdrop] Attaching FileIcon thumbnail ({} B) to /Ask", icon.len());
                            let ask = build_ask_with_icon(&cfg, &transfer_id, &offer, icon);
                            write_tls_cancellable(&mut stream, &ask, &mut is_cancelled)?;
                        } else {
                            write_tls_cancellable(&mut stream, &bytes, &mut is_cancelled)?;
                        }
                        asked_notified = true;
                        on_event(TransferEvent::Asking)?;
                    } else {
                        write_tls_cancellable(&mut stream, &bytes, &mut is_cancelled)?;
                    }
                }
                Action::SetTimer(after) => {
                    deadline = after.map(|d| {
                        // Large videos (100 MB - 4 GB) can take 20-120s for iOS Photos to finalize
                        // after the final TCP byte arrives.
                        let d = if upload_started.is_some() {
                            d.max(finalization_timeout(total_len))
                        } else {
                            d
                        };
                        Instant::now() + d
                    });
                }
                Action::Accepted => {
                    on_event(TransferEvent::Accepted)?;
                }
                Action::SendUpload(head) => {
                    let head = patch_upload_total_bytes(head, total_file_bytes);
                    let t0 = Instant::now();
                    upload_started = Some(t0);
                    eprintln!(
                        "[airdrop] Streaming {} file(s), {} bytes total...",
                        entries.len(),
                        total_len
                    );
                    stream.sock.set_nonblocking(true)?;
                    let upload_res = (|| -> Result<()> {
                        let mut plain = Vec::with_capacity(UPLOAD_BUF_CAP + TLS_RECORD_CHUNK);
                        plain.extend_from_slice(&head);
                        let mut left = total_len;
                        let total_files = entries.len();
                        let mut emit_fn = |piece: &[u8], done_files: usize| -> Result<()> {
                            ensure!(!is_cancelled(), "用户已取消");
                            if peer_socket_broken(&stream.sock) {
                                bail!("对方中断了接收连接");
                            }
                            left = left
                                .checked_sub(piece.len() as u64)
                                .context("archive length underflow")?;
                            // Coalesce into 64 KiB plaintext chunks before feeding 16 KiB TLS records
                            // so 65,540-byte DvZip blocks do not emit tiny 4-byte tail records.
                            plain.extend_from_slice(piece);
                            while plain.len() >= UPLOAD_BUF_CAP {
                                push_tls_cancellable(
                                    &mut stream,
                                    &plain[..UPLOAD_BUF_CAP],
                                    &mut is_cancelled,
                                )?;
                                plain.drain(..UPLOAD_BUF_CAP);
                            }
                            let unsent = plain.len() as u64 + tls::unsent(&stream.sock);
                            let sent_wire = (total_len - left).saturating_sub(unsent);
                            let pct = if total_len == 0 {
                                100
                            } else {
                                ((sent_wire * 100) / total_len).min(99)
                            };
                            let elapsed_s = t0.elapsed().as_secs_f64().max(0.01);
                            let bps = sent_wire as f64 / elapsed_s;
                            let kbps = bps / 1024.0;
                            let rem = total_len.saturating_sub(sent_wire);
                            let eta_secs = if sent_wire >= 64 * 1024 && bps > 1024.0 && rem > 0 {
                                ((rem as f64 / bps).ceil() as u64).min(9999)
                            } else {
                                0
                            };
                            on_event(TransferEvent::Progress {
                                pct,
                                done: done_files,
                                total: total_files,
                                kbps,
                                eta_secs,
                            })?;
                            Ok(())
                        };
                        write_archive(&mut emit_fn)?;
                        ensure!(left == 0, "archive length mismatch: {left} bytes remaining");
                        push_tls_cancellable(&mut stream, &plain, &mut is_cancelled)?;
                        plain.clear();
                        Ok(())
                    })();
                    let _ = stream.sock.set_nonblocking(false);
                    upload_res?;
                    let queued = tls::unsent(&stream.sock);
                    last_unsent = Some(queued);
                    let secs = t0.elapsed().as_secs_f64().max(0.001);
                    eprintln!(
                        "[airdrop] Upload body queued ({total_len} B in {:.2}s, TIOCOUTQ={queued} B)",
                        secs
                    );
                    if queued == 0 && !saving_notified {
                        saving_notified = true;
                        on_event(TransferEvent::Saving)?;
                    }
                    transfer.upload_sent();
                }
                Action::Done(Outcome::Delivered) => {
                    if let Some(t0) = upload_started {
                        let secs = t0.elapsed().as_secs_f64().max(0.001);
                        let kbps = total_len as f64 / 1024.0 / secs;
                        let _ = on_event(TransferEvent::Progress {
                            pct: 100,
                            done: entries.len(),
                            total: entries.len(),
                            kbps,
                            eta_secs: 0,
                        });
                        eprintln!(
                            "[airdrop] SUCCESS! Delivered {} file(s) ({total_len} B in {:.2}s, {:.1} KB/s avg)",
                            entries.len(),
                            secs,
                            kbps
                        );
                    } else {
                        eprintln!(
                            "[airdrop] SUCCESS! Delivered {} file(s) via AirDrop!",
                            entries.len()
                        );
                    }
                    return Ok(());
                }
                Action::Done(Outcome::Declined) => {
                    if timed_out {
                        bail!("等待对方接受超时");
                    }
                    bail!("对方拒绝了接收");
                }
                Action::Done(Outcome::Failed(reason)) => {
                    if timed_out {
                        bail!("等待对方保存响应超时");
                    }
                    bail!("传输失败: {reason}");
                }
            }
        }

        ensure!(!is_cancelled(), "用户已取消");

        if deadline.is_some_and(|d| Instant::now() >= d) {
            deadline = None;
            timed_out = true;
            transfer.timeout();
            continue;
        }

        match stream.read(&mut buf) {
            Ok(0) => transfer.receive_eof(),
            Ok(n) => transfer.receive(&buf[..n]),
            Err(err) => match err.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {
                    // While draining kernel TCP send buffer before HTTP 200 arrives, keep progress advancing!
                    if let Some(t0) = upload_started {
                        let unsent = tls::unsent(&stream.sock);
                        if unsent > 0 {
                            if last_unsent.is_none_or(|prev| unsent < prev) {
                                last_unsent = Some(unsent);
                                deadline = Some(Instant::now() + finalization_timeout(total_len));
                            }
                            let sent_wire = total_len.saturating_sub(unsent);
                            let pct = if total_len == 0 {
                                100
                            } else {
                                ((sent_wire * 100) / total_len).min(99)
                            };
                            let elapsed_s = t0.elapsed().as_secs_f64().max(0.01);
                            let bps = sent_wire as f64 / elapsed_s;
                            let kbps = bps / 1024.0;
                            let eta_secs = if sent_wire >= 64 * 1024 && bps > 1024.0 {
                                ((unsent as f64 / bps).ceil() as u64).min(9999)
                            } else {
                                0
                            };
                            on_event(TransferEvent::Progress {
                                pct,
                                done: entries.len(),
                                total: entries.len(),
                                kbps,
                                eta_secs,
                            })?;
                        } else if !saving_notified {
                            saving_notified = true;
                            on_event(TransferEvent::Saving)?;
                        }
                    }
                }
                ErrorKind::UnexpectedEof => transfer.receive_eof(),
                _ => return Err(err.into()),
            },
        }
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .ok()
        .context("SystemRandom failed")?;
    Ok(bytes)
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn uuid_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex_bytes(&b).to_uppercase();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn patch_upload_total_bytes(head: Vec<u8>, total_bytes: u64) -> Vec<u8> {
    const NEEDLE: &[u8] = b"TotalBytes: 0\r\n";
    if let Some(pos) = head.windows(NEEDLE.len()).position(|w| w == NEEDLE) {
        let replacement = format!("TotalBytes: {total_bytes}\r\n");
        let mut out = Vec::with_capacity(head.len() + replacement.len());
        out.extend_from_slice(&head[..pos]);
        out.extend_from_slice(replacement.as_bytes());
        out.extend_from_slice(&head[pos + NEEDLE.len()..]);
        out
    } else {
        head
    }
}

fn build_ask_with_icon(
    cfg: &Config,
    transfer_id: &str,
    offer: &Offer,
    file_icon: Vec<u8>,
) -> Vec<u8> {
    let request = AskRequest {
        transfer_id: Some(transfer_id.into()),
        transfer_type: None,
        sender_computer_name: cfg.computer_name.clone(),
        sender_model_name: cfg.model_name.clone(),
        sender_id: cfg.sender_id.clone(),
        bundle_id: cfg.bundle_id.clone(),
        sender_record: None,
        file_icon: Some(file_icon),
        offer: offer.clone(),
        described: String::new(),
    };
    let body = plist::to_bytes(&request.to_plist());
    let len = body.len().to_string();
    let mut out = http::post_head(
        "/Ask",
        &[
            ("User-Agent", "AirDrop/1.0"),
            ("Content-Type", "application/octet-stream"),
            ("Connection", "keep-alive"),
            ("Content-Length", &len),
        ],
    );
    out.extend_from_slice(&body);
    out
}

/// Decoded, EXIF-oriented RGB8 thumbnail ready for single or stacked `.jp2` encoding.
pub struct RgbThumb {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

/// Extract an embedded EXIF/TIFF IFD1 JPEG thumbnail (~8–20 KiB) from the first `<= 64 KiB` of a
/// Sony `.JPG` or `.ARW` photo (or a standalone companion video thumbnail JPEG) and decode it into
/// an EXIF-oriented `RgbThumb`.
pub fn decode_exif_thumb_rgb(head: &[u8], total_file_size: u64) -> Option<RgbThumb> {
    let (jpeg, orientation) = extract_exif_jpeg_raw(head, total_file_size)?;
    decode_jpeg_to_rgb(&jpeg, orientation)
}

/// Decode a photo or video thumbnail; for videos, overlays a crisp centered play badge on any
/// companion JPEG frame, or synthesizes a sleek dark video card if no thumbnail JPEG is available.
pub fn decode_media_thumb_rgb(name: &str, head: &[u8], total_file_size: u64) -> Option<RgbThumb> {
    if is_video_name(name) {
        if let Some(mut img) = decode_exif_thumb_rgb(head, total_file_size) {
            overlay_play_badge(&mut img);
            return Some(img);
        }
        return Some(synthesize_video_thumb());
    }
    decode_exif_thumb_rgb(head, total_file_size)
}

/// Convenience helper for single-item callers.
pub fn extract_media_thumb_jp2(name: &str, head: &[u8], total_file_size: u64) -> Option<Vec<u8>> {
    let thumb = decode_media_thumb_rgb(name, head, total_file_size)?;
    encode_rgb_as_jp2(thumb.w, thumb.h, &thumb.rgb)
}

/// Encode 1 thumbnail directly or 2–3 thumbnails as an Apple-style fanned/stacked collage into
/// JPEG 2000 (`.jp2`) for AirDrop `/Ask` `FileIcon`.
pub fn encode_thumbs_as_jp2(thumbs: &[RgbThumb]) -> Option<Vec<u8>> {
    match thumbs {
        [] => None,
        [single] => encode_rgb_as_jp2(single.w, single.h, &single.rgb),
        many => {
            let collage = compose_stacked_icon(&many[..many.len().min(3)]);
            encode_rgb_as_jp2(collage.w, collage.h, &collage.rgb)
        }
    }
}

fn extract_exif_jpeg_raw(head: &[u8], total_file_size: u64) -> Option<(Vec<u8>, u16)> {
    const MAX_ICON: usize = 384 * 1024;
    if head.len() < 16 {
        return None;
    }
    // 1. Standard JPEG: walk markers to APP1 ("Exif\0\0") and parse TIFF IFD0 orientation + IFD1 thumbnail.
    if head.starts_with(&[0xff, 0xd8]) {
        let mut pos = 2usize;
        let mut orientation = 1u16;
        while pos + 4 <= head.len() {
            if head[pos] != 0xff {
                break;
            }
            while pos < head.len() && head[pos] == 0xff {
                pos += 1;
            }
            if pos >= head.len() {
                break;
            }
            let marker = head[pos];
            pos += 1;
            // SOS (0xDA) or EOI (0xD9): image scan starts, stop scanning metadata.
            if marker == 0xda || marker == 0xd9 {
                break;
            }
            if pos + 2 > head.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([head[pos], head[pos + 1]]) as usize;
            if seg_len < 2 || pos + seg_len > head.len() {
                break;
            }
            let seg = &head[pos + 2..pos + seg_len];
            if marker == 0xe1 && seg.len() > 14 && seg.starts_with(b"Exif\0\0") {
                let (thumb_opt, orient) = extract_tiff_ifd1_jpeg(&seg[6..]);
                orientation = orient;
                if let Some(thumb) = thumb_opt {
                    return Some((thumb, orientation));
                }
                if let Some(thumb) = scan_embedded_jpeg(&seg[6..]) {
                    return Some((thumb, orientation));
                }
            }
            pos += seg_len;
        }
        // Fallback: if `head` itself is a complete standalone JPEG <= 384 KiB (either a small photo
        // or a companion Sony video thumbnail `M4ROOT/THMBNL/*T01.JPG`), decode it directly
        // while tolerating trailing zero-padding after EOI (`0xFF 0xD9`).
        if head.len() <= MAX_ICON {
            let trimmed_len = head
                .iter()
                .rposition(|&b| b != 0)
                .map_or(0, |idx| idx + 1);
            let trimmed = &head[..trimmed_len];
            if trimmed.ends_with(&[0xff, 0xd9]) {
                let _ = total_file_size;
                return Some((trimmed.to_vec(), orientation));
            }
        }
        return None;
    }
    // 2. Sony ARW (TIFF container starting with II\x2a\x00 or MM\x00\x2a): parse IFD0 orient + IFD1 thumbnail.
    if head.starts_with(b"II\x2a\x00") || head.starts_with(b"MM\x00\x2a") {
        let (thumb_opt, orient) = extract_tiff_ifd1_jpeg(head);
        if let Some(thumb) = thumb_opt {
            return Some((thumb, orient));
        }
        return scan_embedded_jpeg(head).map(|t| (t, orient));
    }
    None
}

fn extract_tiff_ifd1_jpeg(tiff: &[u8]) -> (Option<Vec<u8>>, u16) {
    if tiff.len() < 8 {
        return (None, 1);
    }
    let le = match &tiff[0..4] {
        b"II\x2a\x00" => true,
        b"MM\x00\x2a" => false,
        _ => return (None, 1),
    };
    let r16 = |off: usize| -> Option<u16> {
        let s: [u8; 2] = tiff.get(off..off + 2)?.try_into().ok()?;
        Some(if le { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    };
    let r32 = |off: usize| -> Option<u32> {
        let s: [u8; 4] = tiff.get(off..off + 4)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    };
    let Some(ifd0) = r32(4).map(|v| v as usize) else {
        return (None, 1);
    };
    let Some(n0) = r16(ifd0).map(|v| v as usize) else {
        return (None, 1);
    };
    let mut orientation = 1u16;
    for i in 0..n0.min(128) {
        if let Some(e) = ifd0.checked_add(2).and_then(|v| v.checked_add(i * 12)) {
            if r16(e) == Some(0x0112) {
                if let Some(v) = r16(e + 8) {
                    orientation = v;
                }
                break;
            }
        }
    }
    let next_ptr = match ifd0.checked_add(2).and_then(|v| v.checked_add(n0.checked_mul(12)?)) {
        Some(p) => p,
        None => return (None, orientation),
    };
    let Some(ifd1) = r32(next_ptr).map(|v| v as usize) else {
        return (None, orientation);
    };
    if ifd1 == 0 {
        return (None, orientation);
    }
    let Some(n1) = r16(ifd1).map(|v| v as usize) else {
        return (None, orientation);
    };
    let mut thumb_off: Option<usize> = None;
    let mut thumb_len: Option<usize> = None;
    for i in 0..n1.min(64) {
        let Some(e) = ifd1.checked_add(2).and_then(|v| v.checked_add(i * 12)) else {
            break;
        };
        let (Some(tag), Some(typ)) = (r16(e), r16(e + 2)) else {
            break;
        };
        let val = if typ == 3 {
            r16(e + 8).map(|v| v as usize)
        } else {
            r32(e + 8).map(|v| v as usize)
        };
        match tag {
            0x0201 => thumb_off = val,
            0x0202 => thumb_len = val,
            _ => {}
        }
    }
    let (Some(off), Some(len)) = (thumb_off, thumb_len) else {
        return (None, orientation);
    };
    if !(128..=65536).contains(&len) {
        return (None, orientation);
    }
    let Some(slice) = off.checked_add(len).and_then(|end| tiff.get(off..end)) else {
        return (None, orientation);
    };
    if slice.starts_with(&[0xff, 0xd8]) && slice.ends_with(&[0xff, 0xd9]) {
        (Some(slice.to_vec()), orientation)
    } else {
        (None, orientation)
    }
}

fn scan_embedded_jpeg(buf: &[u8]) -> Option<Vec<u8>> {
    let start = buf.windows(3).position(|w| w == [0xff, 0xd8, 0xff])?;
    let tail = &buf[start..];
    let end_rel = tail.windows(2).rposition(|w| w == [0xff, 0xd9])?;
    let len = end_rel + 2;
    if (128..=65536).contains(&len) {
        Some(tail[..len].to_vec())
    } else {
        None
    }
}

/// Decode an EXIF JPEG or companion video thumbnail (<= 1920px), apply EXIF orientation,
/// and downsample to <= 320px for fast `.jp2` encoding.
fn decode_jpeg_to_rgb(jpeg: &[u8], orientation: u16) -> Option<RgbThumb> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(jpeg));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let (w, h) = (usize::from(info.width), usize::from(info.height));
    if w == 0 || h == 0 || w > 1920 || h > 1920 {
        return None;
    }
    let raw = decoder.decode().ok()?;
    let ch = raw.len().checked_div(w * h)?;
    let rgb: Vec<u8> = match ch {
        3 => raw,
        1 => {
            let mut out = Vec::with_capacity(w * h * 3);
            for &g in &raw {
                out.extend_from_slice(&[g, g, g]);
            }
            drop(raw);
            out
        }
        4 => {
            let mut out = Vec::with_capacity(w * h * 3);
            for px in raw.chunks_exact(4) {
                out.extend_from_slice(&px[..3]);
            }
            drop(raw);
            out
        }
        _ => return None,
    };

    let (rw, rh, oriented) = rotate_rgb(&rgb, w, h, orientation);
    drop(rgb);

    let max_dim = rw.max(rh);
    let (fw, fh, final_rgb) = if max_dim > 320 {
        let step = ((max_dim + 319) / 320).max(2);
        let nw = (rw / step).max(1);
        let nh = (rh / step).max(1);
        let mut ds = Vec::with_capacity(nw * nh * 3);
        for y in 0..nh {
            for x in 0..nw {
                let off = ((y * step) * rw + (x * step)) * 3;
                ds.extend_from_slice(&oriented[off..off + 3]);
            }
        }
        drop(oriented);
        (nw, nh, ds)
    } else {
        (rw, rh, oriented)
    };
    Some(RgbThumb {
        w: fw,
        h: fh,
        rgb: final_rgb,
    })
}

/// Compose 2 or 3 thumbnails into an Apple-style fanned multi-photo stack (`240x240` RGB8)
/// with crisp white frames, rounded corners, anti-aliased edges, and soft drop shadows.
fn compose_stacked_icon(thumbs: &[RgbThumb]) -> RgbThumb {
    const SIZE: usize = 240;
    // Soft neutral backdrop matching iOS AirDrop notification card surfaces.
    let mut canvas = vec![0u8; SIZE * SIZE * 3];
    for px in canvas.chunks_exact_mut(3) {
        px[0] = 236;
        px[1] = 237;
        px[2] = 242;
    }

    // Back-to-front draw order: (thumb_index, cx, cy, outer_half_w, outer_half_h, angle_deg)
    let cards: &[(usize, f32, f32, f32, f32, f32)] = if thumbs.len() >= 3 {
        &[
            (2, 102.0, 124.0, 74.0, 74.0, -9.5), // 3rd photo: back-left tilt
            (1, 138.0, 118.0, 74.0, 74.0, 8.5),  // 2nd photo: mid-right tilt
            (0, 120.0, 122.0, 78.0, 78.0, 0.0),  // 1st photo: crisp upright hero front
        ]
    } else {
        &[
            (1, 134.0, 116.0, 76.0, 76.0, 8.0),  // 2nd photo: back-right tilt
            (0, 112.0, 124.0, 78.0, 78.0, -1.5), // 1st photo: front hero
        ]
    };

    for &(ti, cx, cy, hw, hh, deg) in cards {
        draw_photo_card(&mut canvas, SIZE, SIZE, &thumbs[ti], cx, cy, hw, hh, deg);
    }

    RgbThumb {
        w: SIZE,
        h: SIZE,
        rgb: canvas,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_photo_card(
    canvas: &mut [u8],
    cw: usize,
    ch: usize,
    img: &RgbThumb,
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    angle_deg: f32,
) {
    const BORDER: f32 = 4.5;
    const RADIUS: f32 = 8.0;
    const SHADOW_DY: f32 = 4.0;
    const SHADOW_BLUR: f32 = 10.0;
    const SHADOW_ALPHA: f32 = 0.24;

    let rad = angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let ihw = hw - BORDER;
    let ihh = hh - BORDER;
    let irad = (RADIUS - BORDER * 0.6).max(2.0);

    // Center-crop source rectangle to preserve aspect ratio inside the square photo frame.
    let src_w = img.w as f32;
    let src_h = img.h as f32;
    let (crop_w, crop_h) = if src_w / src_h > ihw / ihh {
        (src_h * (ihw / ihh), src_h)
    } else {
        (src_w, src_w * (ihh / ihw))
    };
    let crop_x0 = (src_w - crop_w) * 0.5;
    let crop_y0 = (src_h - crop_h) * 0.5;

    let pad = (hw.hypot(hh) + SHADOW_BLUR + SHADOW_DY + 2.0).ceil() as isize;
    let x_min = ((cx as isize) - pad).max(0) as usize;
    let x_max = ((cx as isize) + pad).min(cw as isize - 1) as usize;
    let y_min = ((cy as isize) - pad).max(0) as usize;
    let y_max = ((cy as isize) + pad).min(ch as isize - 1) as usize;

    let sd_rrect = |u: f32, v: f32, rx: f32, ry: f32, r: f32| -> f32 {
        let qx = u.abs() - (rx - r);
        let qy = v.abs() - (ry - r);
        if qx <= 0.0 && qy <= 0.0 {
            qx.max(qy) - r
        } else {
            qx.max(0.0).hypot(qy.max(0.0)) - r
        }
    };

    for y in y_min..=y_max {
        let dy = y as f32 + 0.5 - cy;
        let sdy = dy - SHADOW_DY;
        for x in x_min..=x_max {
            let dx = x as f32 + 0.5 - cx;
            // Inverse rotate into card local coordinates
            let u = dx * cos_a + dy * sin_a;
            let v = -dx * sin_a + dy * cos_a;
            let dist = sd_rrect(u, v, hw, hh, RADIUS);

            let off = (y * cw + x) * 3;
            // 1. Soft drop shadow behind card
            if dist > -1.0 {
                let su = dx * cos_a + sdy * sin_a;
                let sv = -dx * sin_a + sdy * cos_a;
                let sdist = sd_rrect(su, sv, hw, hh, RADIUS);
                if sdist < SHADOW_BLUR {
                    let t = 1.0 - (sdist.max(0.0) / SHADOW_BLUR);
                    let sa = SHADOW_ALPHA * t * t;
                    let inv = 1.0 - sa;
                    canvas[off] = (canvas[off] as f32 * inv) as u8;
                    canvas[off + 1] = (canvas[off + 1] as f32 * inv) as u8;
                    canvas[off + 2] = (canvas[off + 2] as f32 * inv) as u8;
                }
            }

            // 2. Anti-aliased card exterior + crisp white border + bilinear-sampled photo interior
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                let idist = sd_rrect(u, v, ihw, ihh, irad);
                let (sr, sg, sb) = if idist < 0.75 {
                    let sx = crop_x0 + ((u + ihw) / (2.0 * ihw)).clamp(0.0, 1.0) * (crop_w - 1.0).max(0.0);
                    let sy = crop_y0 + ((v + ihh) / (2.0 * ihh)).clamp(0.0, 1.0) * (crop_h - 1.0).max(0.0);
                    let (pr, pg, pb) = sample_bilinear(img, sx, sy);
                    let icov = (0.5 - idist).clamp(0.0, 1.0);
                    (
                        pr * icov + 255.0 * (1.0 - icov),
                        pg * icov + 255.0 * (1.0 - icov),
                        pb * icov + 255.0 * (1.0 - icov),
                    )
                } else {
                    (255.0, 255.0, 255.0)
                };
                let inv = 1.0 - cov;
                canvas[off] = (sr * cov + canvas[off] as f32 * inv).clamp(0.0, 255.0) as u8;
                canvas[off + 1] = (sg * cov + canvas[off + 1] as f32 * inv).clamp(0.0, 255.0) as u8;
                canvas[off + 2] = (sb * cov + canvas[off + 2] as f32 * inv).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Overlay an anti-aliased translucent dark circle + pure-white Play triangle on a video frame.
fn overlay_play_badge(img: &mut RgbThumb) {
    let (w, h) = (img.w, img.h);
    if w < 32 || h < 32 {
        return;
    }
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let rad = (w.min(h) as f32 * 0.24).clamp(14.0, 46.0);
    let ring = (rad * 0.08).max(1.5);

    // Right-pointing equilateral play triangle slightly nudged right for optical centering.
    let tx0 = cx - rad * 0.30;
    let tx1 = cx + rad * 0.48;
    let ty_half = rad * 0.44;
    let p0 = (tx0, cy - ty_half);
    let p1 = (tx0, cy + ty_half);
    let p2 = (tx1, cy);

    // Precompute outward unit normals for the 3 CCW (screen-space) edges so negative = inside.
    let mk_edge = |a: (f32, f32), b: (f32, f32)| -> (f32, f32, f32, f32) {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let inv = 1.0 / dx.hypot(dy).max(1e-4);
        (a.0, a.1, -dy * inv, dx * inv)
    };
    let e0 = mk_edge(p0, p1);
    let e1 = mk_edge(p1, p2);
    let e2 = mk_edge(p2, p0);

    let y0 = ((cy - rad - 2.0).floor() as isize).max(0) as usize;
    let y1 = ((cy + rad + 2.0).ceil() as isize).min(h as isize - 1) as usize;
    let x0 = ((cx - rad - 2.0).floor() as isize).max(0) as usize;
    let x1 = ((cx + rad + 2.0).ceil() as isize).min(w as isize - 1) as usize;

    for y in y0..=y1 {
        let py = y as f32 + 0.5;
        for x in x0..=x1 {
            let px = x as f32 + 0.5;
            let dist = (px - cx).hypot(py - cy);
            if dist > rad + 1.0 {
                continue;
            }
            let off = (y * w + x) * 3;
            let cov = (rad + 0.5 - dist).clamp(0.0, 1.0);
            // Dark frosted circle backdrop + crisp subtle white rim
            let rim = (1.0 - ((dist - (rad - ring)).abs() / ring).clamp(0.0, 1.0)) * 0.55;
            let bg_a = 0.52 * cov;
            let mut r = img.rgb[off] as f32 * (1.0 - bg_a) + 14.0 * bg_a;
            let mut g = img.rgb[off + 1] as f32 * (1.0 - bg_a) + 16.0 * bg_a;
            let mut b = img.rgb[off + 2] as f32 * (1.0 - bg_a) + 20.0 * bg_a;
            if rim > 0.01 {
                let ra = rim * cov;
                r = r * (1.0 - ra) + 255.0 * ra;
                g = g * (1.0 - ra) + 255.0 * ra;
                b = b * (1.0 - ra) + 255.0 * ra;
            }
            // Signed distance to interior of play triangle (negative = inside)
            let d0 = (px - e0.0) * e0.2 + (py - e0.1) * e0.3;
            let d1 = (px - e1.0) * e1.2 + (py - e1.1) * e1.3;
            let d2 = (px - e2.0) * e2.2 + (py - e2.1) * e2.3;
            let td = d0.max(d1).max(d2);
            if td < 1.0 {
                let tcov = (0.5 - td).clamp(0.0, 1.0) * 0.96;
                r = r * (1.0 - tcov) + 255.0 * tcov;
                g = g * (1.0 - tcov) + 255.0 * tcov;
                b = b * (1.0 - tcov) + 255.0 * tcov;
            }
            img.rgb[off] = r.clamp(0.0, 255.0) as u8;
            img.rgb[off + 1] = g.clamp(0.0, 255.0) as u8;
            img.rgb[off + 2] = b.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Clean dark slate video card thumbnail with centered play badge (fallback when no JPEG thumb exists).
fn synthesize_video_thumb() -> RgbThumb {
    const W: usize = 240;
    const H: usize = 160;
    let mut rgb = vec![0u8; W * H * 3];
    for y in 0..H {
        let fy = y as f32 / (H - 1) as f32;
        for x in 0..W {
            let fx = x as f32 / (W - 1) as f32;
            let off = (y * W + x) * 3;
            // Subtle dark graphite gradient with tiny Sony Alpha Orange corner warmth
            let glow = (1.0 - ((fx - 0.5).hypot(fy - 0.5) * 1.4)).clamp(0.0, 1.0);
            let mut r = 24.0 + 18.0 * glow + 10.0 * (1.0 - fy);
            let mut g = 26.0 + 16.0 * glow + 6.0 * (1.0 - fy);
            let mut b = 32.0 + 20.0 * glow + 8.0 * fy;
            // Subtle 16:9 letterbox / film-sprocket top & bottom bars
            if y < 14 || y >= H - 14 {
                r *= 0.45;
                g *= 0.45;
                b *= 0.45;
                if (x + 6) % 24 < 10 && (y >= 4 && y < 10 || y >= H - 10 && y < H - 4) {
                    r += 34.0;
                    g += 36.0;
                    b += 42.0;
                }
            }
            rgb[off] = r.clamp(0.0, 255.0) as u8;
            rgb[off + 1] = g.clamp(0.0, 255.0) as u8;
            rgb[off + 2] = b.clamp(0.0, 255.0) as u8;
        }
    }
    let mut img = RgbThumb { w: W, h: H, rgb };
    overlay_play_badge(&mut img);
    img
}

fn sample_bilinear(img: &RgbThumb, sx: f32, sy: f32) -> (f32, f32, f32) {
    let x0 = (sx.floor() as usize).min(img.w - 1);
    let y0 = (sy.floor() as usize).min(img.h - 1);
    let x1 = (x0 + 1).min(img.w - 1);
    let y1 = (y0 + 1).min(img.h - 1);
    let fx = sx - x0 as f32;
    let fy = sy - y0 as f32;

    let p = |x: usize, y: usize| -> [f32; 3] {
        let o = (y * img.w + x) * 3;
        [
            img.rgb[o] as f32,
            img.rgb[o + 1] as f32,
            img.rgb[o + 2] as f32,
        ]
    };
    let c00 = p(x0, y0);
    let c10 = p(x1, y0);
    let c01 = p(x0, y1);
    let c11 = p(x1, y1);

    let lerp = |i: usize| -> f32 {
        let top = c00[i] + (c10[i] - c00[i]) * fx;
        let bot = c01[i] + (c11[i] - c01[i]) * fx;
        top + (bot - top) * fy
    };
    (lerp(0), lerp(1), lerp(2))
}

/// Encode an RGB8 image as a `.jp2` JPEG 2000 container required by Apple AirDrop `/Ask` `FileIcon`.
fn encode_rgb_as_jp2(fw: usize, fh: usize, final_rgb: &[u8]) -> Option<Vec<u8>> {
    let n = fw * fh;
    let mut r_plane = Vec::with_capacity(n);
    let mut g_plane = Vec::with_capacity(n);
    let mut b_plane = Vec::with_capacity(n);
    for px in final_rgb.chunks_exact(3) {
        r_plane.push(i32::from(px[0]));
        g_plane.push(i32::from(px[1]));
        b_plane.push(i32::from(px[2]));
    }
    let mk_comp = |data: Vec<i32>| openjp2::CoreImageComp {
        dx: 1,
        dy: 1,
        w: fw as u32,
        h: fh as u32,
        x0: 0,
        y0: 0,
        prec: 8,
        bpp: 8,
        sgnd: 0,
        resno_decoded: 0,
        factor: 0,
        alpha: 0,
        data,
    };
    let core = openjp2::CoreImage {
        x0: 0,
        y0: 0,
        x1: fw as u32,
        y1: fh as u32,
        numcomps: 3,
        color_space: openjp2::ColorSpace::Srgb,
        comps: vec![mk_comp(r_plane), mk_comp(g_plane), mk_comp(b_plane)],
        icc_profile_buf: Vec::new(),
        icc_profile_is_cielab: false,
    };
    let min_dim = fw.min(fh);
    let num_res = if min_dim >= 64 {
        4
    } else if min_dim >= 16 {
        3
    } else {
        1
    };
    let params = openjp2::EncodeParameters::new()
        .irreversible(true)
        .num_resolutions(num_res)
        .layer_rate(12.0);
    openjp2::Image::from_core_image(core).encode_jp2(params).ok()
}

fn rotate_rgb(src: &[u8], w: usize, h: usize, orientation: u16) -> (usize, usize, Vec<u8>) {
    match orientation {
        3 => {
            let mut out = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 3;
                    let di = ((h - 1 - y) * w + (w - 1 - x)) * 3;
                    out[di..di + 3].copy_from_slice(&src[si..si + 3]);
                }
            }
            (w, h, out)
        }
        6 => {
            // 90 deg CW: (x, y) -> (h - 1 - y, x), new size (h, w)
            let mut out = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 3;
                    let di = (x * h + (h - 1 - y)) * 3;
                    out[di..di + 3].copy_from_slice(&src[si..si + 3]);
                }
            }
            (h, w, out)
        }
        8 => {
            // 270 deg CW (90 CCW): (x, y) -> (y, w - 1 - x), new size (h, w)
            let mut out = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 3;
                    let di = ((w - 1 - x) * h + y) * 3;
                    out[di..di + 3].copy_from_slice(&src[si..si + 3]);
                }
            }
            (h, w, out)
        }
        _ => (w, h, src.to_vec()),
    }
}
