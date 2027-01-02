//! Unix domain socket daemon for in-camera `AirDrop.mod` integration.
//!
//! Socket path: `/tmp_network/airdrop/ctl.sock`
//! Protocol (UTF-8 lines terminated by `\n`):
//!   Client -> Daemon:
//!     PING                 (replies `PONG`)
//!     BROWSE [auto|6|44|149] (starts Wi-Fi + auto-channel AWDL + BLE wake)
//!     STOP                 (cancels browse & powers off Wi-Fi)
//!     SEND <dev_idx> <n>   (followed by <n> lines of `FILE <size> <name>`, then waits for `READY`,
//!                           then streams raw bytes of all <n> files sequentially on the same socket)
//!   Daemon -> Client:
//!     STATUS <text>
//!     DEV <idx> <mac> <name>
//!     ASKING
//!     READY
//!     PROGRESS <pct> <done> <total> <kbps>
//!     DONE
//!     IDLE
//!     ERR <message>

use crate::{
    airdrop::{
        self, ActiveSession, ChannelMode, DiscoverPool, DiscoveredDevice, Options, TransferEvent,
    },
    archive,
    tunnel::TunnelKind,
    wifi,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub const SOCK_PATH: &str = "/tmp_network/airdrop/ctl.sock";
const ACCEPT_POLL_MS: i32 = 250;
const BROWSE_POLL_MS: i32 = 100;
const INITIAL_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CMD_LINE: usize = 4096;
const MAX_DAEMON_LOG_BYTES: i64 = 128 * 1024;

/// Keep `/tmp_network/airdrop/daemon.log` bounded in volatile RAM tmpfs across long camera uptimes.
fn trim_daemon_log_if_large() {
    // SAFETY: fstat/ftruncate/lseek on stderr fd 2 are safe; ignore errors when stderr is a tty/pipe.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(2, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            if st.st_size > MAX_DAEMON_LOG_BYTES {
                let _ = libc::ftruncate(2, 0);
                let _ = libc::lseek(2, 0, libc::SEEK_SET);
            }
        }
    }
}

pub struct DaemonConfig {
    pub iface: String,
    pub default_channel: ChannelMode,
    pub manage_wifi: bool,
    pub camera_name: String,
    pub tunnel: TunnelKind,
    pub ble_wake: bool,
    pub bt_port: String,
    pub search_secs: u64,
}

pub fn run(cfg: DaemonConfig) -> Result<()> {
    let sock_path = Path::new(SOCK_PATH);
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path)
        .with_context(|| format!("bind Unix socket {SOCK_PATH}"))?;
    listener.set_nonblocking(true)?;
    eprintln!("[daemon] Listening on {SOCK_PATH}");

    while !crate::shutdown_requested() {
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pfd is a valid single pollfd struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, ACCEPT_POLL_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            eprintln!("[daemon] listener poll error: {err}");
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if rc == 0 {
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(err) = handle_client(stream, &cfg) {
                    eprintln!("[daemon] client session error: {err:#}");
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => {
                eprintln!("[daemon] accept error: {err}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    let _ = fs::remove_file(sock_path);
    eprintln!("[daemon] Shutdown clean.");
    Ok(())
}

fn send_line(w: &mut UnixStream, line: &str) -> Result<()> {
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()?;
    Ok(())
}

/// Read one `\n`-terminated raw line from `stream` into `rx_buf` without losing pipelined trailing bytes.
fn read_initial_line(stream: &mut UnixStream, rx_buf: &mut Vec<u8>) -> Result<Option<String>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(INITIAL_CMD_TIMEOUT))?;
    let mut chunk = [0u8; 512];
    loop {
        if let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&rx_buf[..pos]).trim().to_string();
            rx_buf.drain(..=pos);
            return Ok(Some(line));
        }
        ensure!(rx_buf.len() < MAX_CMD_LINE, "initial command line too long");
        match stream.read(&mut chunk) {
            Ok(0) => {
                if rx_buf.is_empty() {
                    return Ok(None);
                }
                let line = String::from_utf8_lossy(rx_buf).trim().to_string();
                rx_buf.clear();
                return Ok(Some(line));
            }
            Ok(k) => rx_buf.extend_from_slice(&chunk[..k]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                if crate::shutdown_requested() {
                    return Ok(None);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Non-blocking check for client disconnect or `STOP` while `ActiveSession::open()` is running.
fn poll_client_cancel_open(fd: RawFd, rx_buf: &mut Vec<u8>) -> bool {
    if crate::shutdown_requested() {
        return true;
    }
    if let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
        if String::from_utf8_lossy(&rx_buf[..pos]).trim() == "STOP" {
            return true;
        }
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    // SAFETY: pfd is a valid single pollfd struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc <= 0 {
        return false;
    }
    if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
        let mut tmp = [0u8; 256];
        // SAFETY: valid buffer of length 256.
        let n = unsafe { libc::recv(fd, tmp.as_mut_ptr().cast(), tmp.len(), libc::MSG_DONTWAIT) };
        if n == 0 {
            return true;
        }
        if n > 0 {
            rx_buf.extend_from_slice(&tmp[..n as usize]);
            if let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
                if String::from_utf8_lossy(&rx_buf[..pos]).trim() == "STOP" {
                    return true;
                }
            }
        } else if (pfd.revents & libc::POLLHUP) != 0 {
            return true;
        }
    }
    false
}

/// Non-blocking check whether the client disconnected (`POLLHUP` / `POLLERR` / EOF).
/// Safe to call during all transfer phases: Linux `unix_poll` raises `POLLHUP` immediately
/// on peer `close()` even when unread bytes remain in the kernel receive queue.
fn client_disconnected(fd: RawFd, check_eof_peek: bool) -> bool {
    if crate::shutdown_requested() {
        return true;
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    // SAFETY: pfd is a valid single pollfd struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc <= 0 {
        return false;
    }
    if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    if !check_eof_peek {
        return false;
    }
    // Peek without consuming any buffered bytes: 0 means client closed fd.
    let mut b = [0u8; 1];
    // SAFETY: valid 1-byte buffer.
    let n = unsafe {
        libc::recv(
            fd,
            b.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
}

fn validate_file_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "empty filename");
    ensure!(
        name != "."
            && name != ".."
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains('\0'),
        "invalid filename: {name}"
    );
    Ok(())
}

fn handle_client(mut stream: UnixStream, cfg: &DaemonConfig) -> Result<()> {
    trim_daemon_log_if_large();
    let mut rx_buf: Vec<u8> = Vec::with_capacity(512);
    let Some(cmd) = read_initial_line(&mut stream, &mut rx_buf)? else {
        return Ok(());
    };
    if cmd == "PING" {
        send_line(&mut stream, "PONG")?;
        return Ok(());
    }
    if cmd == "QUIT" {
        let _ = send_line(&mut stream, "BYE");
        crate::request_shutdown();
        return Ok(());
    }

    let cmd_parts: Vec<&str> = cmd.splitn(4, ' ').collect();
    if cmd_parts.is_empty() || cmd_parts[0] != "BROWSE" {
        let _ = send_line(&mut stream, "ERR expected BROWSE");
        return Ok(());
    }

    let channel_mode = match cmd_parts.get(1).copied() {
        None | Some("") | Some("auto") => cfg.default_channel,
        Some("6") => ChannelMode::Fixed(6),
        Some("44") => ChannelMode::Fixed(44),
        Some("149") => ChannelMode::Fixed(149),
        Some(other) => {
            let _ = send_line(&mut stream, &format!("ERR invalid channel {other}"));
            return Ok(());
        }
    };

    let fast_requested = cmd_parts.get(2).copied() == Some("fast");
    let explicit_pref_name = cmd_parts
        .get(3)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let mut pref_target = wifi::load_last_target();
    if let Some(req_name) = explicit_pref_name {
        let matches_cached = pref_target
            .as_ref()
            .is_some_and(|t| t.name.eq_ignore_ascii_case(req_name));
        if !matches_cached {
            pref_target = Some(wifi::LastTarget {
                mac: None,
                channel: 0,
                devclass: 0,
                awdl_name: String::new(),
                name: req_name.to_string(),
            });
        }
    }
    let mut fast_auto = fast_requested && pref_target.is_some();
    let mut focused_only = fast_auto;

    let opts = Options {
        iface: cfg.iface.clone(),
        channel: channel_mode,
        manage_wifi: cfg.manage_wifi,
        camera_name: cfg.camera_name.clone(),
        tunnel: cfg.tunnel,
        ble_wake: cfg.ble_wake,
        bt_port: cfg.bt_port.clone(),
        search_secs: cfg.search_secs,
    };

    let client_fd = stream.as_raw_fd();
    let mut session = match ActiveSession::open(
        &opts,
        |msg| {
            let _ = send_line(&mut stream, &format!("STATUS {msg}"));
        },
        || poll_client_cancel_open(client_fd, &mut rx_buf),
    ) {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("{err:#}").replace(['\r', '\n'], " ");
            let _ = send_line(&mut stream, &format!("ERR {msg}"));
            return Err(err);
        }
    };

    let init_status = if let Some(ref pref) = pref_target.as_ref().filter(|_| fast_auto) {
        format!(
            "STATUS 正在快速搜索「{}」(信道 {})...",
            pref.name, session.channel
        )
    } else {
        format!("STATUS 正在搜索附近设备 (信道 {})...", session.channel)
    };
    if send_line(&mut stream, &init_status).is_err() {
        drop(stream);
        let _ = session.close();
        return Ok(());
    }

    let mut pool = DiscoverPool::new();
    let mut found: Vec<DiscoveredDevice> = Vec::new();
    let candidates = wifi::auto_channel_order();
    let mut ch_started = Instant::now();
    let fast_started = Instant::now();
    const FAST_FOCUS_TIMEOUT: Duration = Duration::from_secs(5);

    let action = loop {
        if crate::shutdown_requested() {
            break None;
        }

        // Auto-widen from focused fast-target search to all devices if target wasn't found in 5s
        if fast_auto && fast_started.elapsed() >= FAST_FOCUS_TIMEOUT {
            fast_auto = false;
            focused_only = false;
            let _ = send_line(&mut stream, "FAST_FALLBACK");
            if let Some(ref pref) = pref_target {
                let _ = send_line(
                    &mut stream,
                    &format!("STATUS 未发现「{}」，已展开附近设备...", pref.name),
                );
            }
        }

        // 1. Trigger /Discover for any eligible valid AWDL peer (priority-ordered for last target!)
        let peers = match session.link.peers() {
            Ok(p) => p,
            Err(err) => {
                let msg = format!("{err:#}").replace(['\r', '\n'], " ");
                let _ = send_line(&mut stream, &format!("ERR {msg}"));
                drop(stream);
                let _ = session.close();
                return Err(err);
            }
        };
        let snaps = session.link.snapshots();
        pool.schedule_prioritized(&session.link, &peers, &snaps, pref_target.as_ref(), focused_only);

        // 2. Collect completed /Discover results
        for (mac, res, dt) in pool.drain_ready() {
            match res {
                Ok(name) => {
                    eprintln!(
                        "[daemon] FOUND receiver: \"{name}\" ({mac}) on ch {} in {:.1}s",
                        session.channel,
                        dt.as_secs_f32()
                    );
                    wifi::save_cached_channel(session.channel);
                    let clean_name = name.replace(['\r', '\n'], " ");
                    let dev_idx = if let Some(existing) = found.iter().position(|d| d.mac == mac) {
                        existing
                    } else {
                        let idx = found.len();
                        found.push(DiscoveredDevice {
                            mac,
                            name: clean_name.clone(),
                        });
                        if send_line(&mut stream, &format!("DEV {idx} {mac} {clean_name}")).is_err()
                        {
                            drop(stream);
                            let _ = session.close();
                            return Ok(());
                        }
                        idx
                    };
                    if fast_auto {
                        if let Some(ref pref) = pref_target {
                            if clean_name.eq_ignore_ascii_case(&pref.name) {
                                fast_auto = false;
                                focused_only = false;
                                eprintln!(
                                    "[daemon] FAST_MATCH idx={dev_idx} \"{clean_name}\" ({mac})"
                                );
                                if send_line(&mut stream, &format!("FAST_MATCH {dev_idx}")).is_err()
                                {
                                    drop(stream);
                                    let _ = session.close();
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    eprintln!(
                        "[daemon] /Discover failed for {mac} after {:.1}s: {err:#}",
                        dt.as_secs_f32()
                    );
                }
            }
        }

        // 3. Self-healing channel rotation if Auto mode found 0 AirDrop receivers on current channel
        if channel_mode == ChannelMode::Auto
            && cfg.manage_wifi
            && found.is_empty()
            && ch_started.elapsed() >= session.rotate_budget()
        {
            let next_ch = session.next_auto_channel(&candidates);
            let _ = send_line(
                &mut stream,
                &format!("STATUS 切换信道 {next_ch} 继续搜索..."),
            );
            match session.into_channel(&opts, next_ch) {
                Ok(new_sess) => {
                    session = new_sess;
                    pool.reset();
                    ch_started = Instant::now();
                    let st_msg = if let Some(ref pref) = pref_target.as_ref().filter(|_| fast_auto) {
                        format!(
                            "STATUS 正在快速搜索「{}」(信道 {})...",
                            pref.name, session.channel
                        )
                    } else {
                        format!("STATUS 正在搜索附近设备 (信道 {})...", session.channel)
                    };
                    let _ = send_line(&mut stream, &st_msg);
                }
                Err(err) => {
                    let msg = format!("{err:#}").replace(['\r', '\n'], " ");
                    let _ = send_line(&mut stream, &format!("ERR {msg}"));
                    return Err(err);
                }
            }
        }

        // 4. Check already-buffered command line first, then poll() client fd for instant <1ms wake!
        if let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
            let first = String::from_utf8_lossy(&rx_buf[..pos]).trim().to_string();
            rx_buf.drain(..=pos);
            if first == "ALL" {
                fast_auto = false;
                focused_only = false;
                let _ = send_line(
                    &mut stream,
                    &format!("STATUS 正在搜索附近设备 (信道 {})...", session.channel),
                );
                continue;
            }
            break Some(first);
        }

        let mut pfd = libc::pollfd {
            fd: client_fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        // SAFETY: pfd is a valid single pollfd struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, BROWSE_POLL_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            break None;
        }
        if rc > 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                break None;
            }
            if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                let mut chunk = [0u8; 512];
                // SAFETY: valid 512-byte buffer.
                let n = unsafe {
                    libc::recv(
                        client_fd,
                        chunk.as_mut_ptr().cast(),
                        chunk.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n == 0 {
                    break None;
                } else if n > 0 {
                    rx_buf.extend_from_slice(&chunk[..n as usize]);
                    if let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
                        let first = String::from_utf8_lossy(&rx_buf[..pos]).trim().to_string();
                        rx_buf.drain(..=pos);
                        if first == "ALL" {
                            fast_auto = false;
                            focused_only = false;
                            let _ = send_line(
                                &mut stream,
                                &format!("STATUS 正在搜索附近设备 (信道 {})...", session.channel),
                            );
                            continue;
                        }
                        break Some(first);
                    }
                    if rx_buf.len() > MAX_CMD_LINE {
                        let _ = send_line(&mut stream, "ERR command line too long");
                        break None;
                    }
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != ErrorKind::WouldBlock && err.kind() != ErrorKind::Interrupted {
                        break None;
                    }
                }
            }
        }
    };

    let Some(cmd_line) = action else {
        drop(stream);
        let _ = session.close();
        return Ok(());
    };

    if cmd_line == "STOP" {
        let _ = send_line(&mut stream, "IDLE");
        drop(stream);
        let _ = session.close();
        return Ok(());
    }

    // Switch to blocking reads with 30s timeout for SEND FILE headers + raw file byte stream
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;

    let mut session = Some(session);
    let res = (|| -> Result<()> {
        let parts: Vec<&str> = cmd_line.split_whitespace().collect();
        let has_head = parts.len() == 3 && parts[0] == "SEND2";
        if parts.len() != 3 || (parts[0] != "SEND" && !has_head) {
            bail!("invalid command: {cmd_line}");
        }
        let dev_idx: usize = parts[1].parse().context("bad dev_idx")?;
        let file_count: usize = parts[2].parse().context("bad file_count")?;
        let dev = found
            .get(dev_idx)
            .cloned()
            .context("device index out of range")?;
        if file_count == 0 || file_count > 64 {
            bail!("invalid file_count {file_count}");
        }
        drop(found);

        // Chain any raw bytes already buffered after the SEND line with the blocking socket (64 KiB buffer)
        let mut chained = BufReader::with_capacity(
            64 * 1024,
            std::io::Cursor::new(rx_buf).chain(stream.try_clone()?),
        );
        let mut raw_files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let mut fline = String::new();
            let n = chained.read_line(&mut fline)?;
            if n == 0 {
                bail!("unexpected EOF reading FILE header");
            }
            let stripped = fline.trim_end_matches(['\r', '\n']);
            let fparts: Vec<&str> = stripped.splitn(3, ' ').collect();
            if fparts.len() != 3 || fparts[0] != "FILE" {
                bail!("expected FILE <size> <name>, got: {stripped}");
            }
            let size: u64 = fparts[1].parse().context("bad file size")?;
            ensure!(
                size <= archive::ODC_MAX_SIZE,
                "file size {size} exceeds 8 GiB CPIO odc limit"
            );
            let name = fparts[2].to_string();
            validate_file_name(&name)?;
            raw_files.push((name, size));
        }

        let entries = archive::deduplicate_entries(raw_files);
        let mut file_icon: Option<Vec<u8>> = None;
        if has_head {
            let mut hline = String::new();
            let n = chained.read_line(&mut hline)?;
            if n == 0 {
                bail!("unexpected EOF reading HEAD/HEADS header");
            }
            let hparts: Vec<&str> = hline.trim_end_matches(['\r', '\n']).split_whitespace().collect();
            if hparts.len() == 2 && hparts[0] == "HEAD" {
                let hlen: usize = hparts[1].parse().context("bad HEAD length")?;
                ensure!(hlen <= 384 * 1024, "HEAD length {hlen} exceeds 384 KiB");
                let mut hbuf = vec![0u8; hlen];
                if hlen > 0 {
                    chained.read_exact(&mut hbuf)?;
                }
                if let Some(first) = entries.first() {
                    file_icon = airdrop::extract_media_thumb_jp2(&first.name, &hbuf, first.size);
                }
            } else if hparts.len() == 2 && hparts[0] == "HEADS" {
                let hcnt: usize = hparts[1].parse().context("bad HEADS count")?;
                ensure!(hcnt <= 3, "HEADS count {hcnt} exceeds 3");
                let mut thumbs = Vec::with_capacity(hcnt);
                for idx in 0..hcnt {
                    let mut sub = String::new();
                    let m = chained.read_line(&mut sub)?;
                    if m == 0 {
                        bail!("unexpected EOF reading HEAD #{idx}");
                    }
                    let sp: Vec<&str> = sub.trim_end_matches(['\r', '\n']).split_whitespace().collect();
                    if sp.len() != 2 || sp[0] != "HEAD" {
                        bail!("expected HEAD <len>, got: {}", sub.trim());
                    }
                    let hlen: usize = sp[1].parse().context("bad HEAD length")?;
                    ensure!(hlen <= 384 * 1024, "HEAD length {hlen} exceeds 384 KiB");
                    let mut hbuf = vec![0u8; hlen];
                    if hlen > 0 {
                        chained.read_exact(&mut hbuf)?;
                    }
                    if let Some(entry) = entries.get(idx) {
                        if let Some(rgb) = airdrop::decode_media_thumb_rgb(&entry.name, &hbuf, entry.size) {
                            thumbs.push(rgb);
                        }
                    }
                }
                file_icon = airdrop::encode_thumbs_as_jp2(&thumbs);
            } else {
                bail!("expected HEAD/HEADS <n>, got: {}", hline.trim());
            }
        }
        if let Some(s) = session.take() {
            if let Some(ref w) = s.wake {
                w.hold();
            }
            session = Some(s.maybe_upgrade_to_5g(
                &opts,
                dev.mac,
                |msg| {
                    let _ = send_line(&mut stream, &format!("STATUS {msg}"));
                },
                || client_disconnected(client_fd, false),
            )?);
        }
        let sess = session.as_ref().context("AWDL session unavailable")?;
        sess.link.keep_awake(dev.mac);
        let addr = airdrop::peer_addr(&sess.link, dev.mac);

        let accepted = Arc::new(AtomicBool::new(false));
        let accepted_for_cancel = Arc::clone(&accepted);
        let upload_read_done = Arc::new(AtomicBool::new(false));
        let upload_read_done_for_cancel = Arc::clone(&upload_read_done);
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let mut last_pct: u64 = 101;

        airdrop::run_transfer(
            addr,
            &cfg.camera_name,
            &entries,
            file_icon,
            |ev| match ev {
                TransferEvent::Asking => send_line(&mut stream, "ASKING"),
                TransferEvent::Accepted => {
                    accepted.store(true, Ordering::SeqCst);
                    if let Some(ref w) = sess.wake {
                        w.stop();
                    }
                    if sess.channel > 14 {
                        wifi::set_tx_power_dbm(wifi::xfer_tx_power_dbm());
                    }
                    send_line(&mut stream, "READY")
                }
                TransferEvent::Progress {
                    pct,
                    done,
                    total,
                    kbps,
                    eta_secs,
                } => {
                    let elapsed = last_emit.elapsed();
                    let should_emit = (pct == 100 && pct != last_pct)
                        || (pct != last_pct && elapsed >= Duration::from_millis(250))
                        || elapsed >= Duration::from_millis(500);
                    if should_emit {
                        last_pct = pct;
                        last_emit = Instant::now();
                        send_line(
                            &mut stream,
                            &format!("PROGRESS {pct} {done} {total} {:.0} {eta_secs}", kbps),
                        )?;
                    }
                    Ok(())
                }
                TransferEvent::Saving => send_line(&mut stream, "STATUS 等待对方保存..."),
            },
            |emit| {
                archive::stream_write_from_reader(&entries, &mut chained, emit)?;
                upload_read_done.store(true, Ordering::SeqCst);
                Ok(())
            },
            || {
                let peek_eof = !accepted_for_cancel.load(Ordering::SeqCst)
                    || upload_read_done_for_cancel.load(Ordering::SeqCst);
                client_disconnected(client_fd, peek_eof)
            },
        )?;
        // Remember successful receiver (MAC, 5G channel, AWDL name, devclass, display name)
        // for ultra-fast priority discovery & 1-click reconnect on subsequent sends!
        let snaps_end = sess.link.snapshots();
        let snap = snaps_end.iter().find(|s| s.mac == dev.mac);
        wifi::save_last_target(&wifi::LastTarget {
            mac: Some(dev.mac),
            channel: sess.channel,
            devclass: snap.map_or(0, |s| s.devclass),
            awdl_name: snap.map(|s| s.name.clone()).unwrap_or_default(),
            name: dev.name.clone(),
        });
        send_line(&mut stream, "DONE")?;
        Ok(())
    })();

    if let Err(ref err) = res {
        let msg = format!("{err:#}").replace(['\r', '\n'], " ");
        let _ = send_line(&mut stream, &format!("ERR {msg}"));
    }
    // Close client socket before `session.close()` (1-3s R_WLAN teardown) so AirDrop.mod gets instant POLLHUP.
    drop(stream);

    if let Some(s) = session {
        let rep = s.close();
        eprintln!("[daemon] Session closed:\n  {rep}");
    }
    res
}
