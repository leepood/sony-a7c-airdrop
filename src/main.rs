//! Sony ILCE-7C (Broadcom BCM4339 / Linux 3.0.27) AirDrop Engine & Daemon.

#[cfg(target_os = "linux")]
mod airdrop;
#[cfg(target_os = "linux")]
mod archive;
#[cfg(target_os = "linux")]
mod daemon;
#[cfg(target_os = "linux")]
mod link;
#[cfg(target_os = "linux")]
mod radio;
#[cfg(target_os = "linux")]
mod relay;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(target_os = "linux")]
mod tcp;
#[cfg(target_os = "linux")]
mod tls;
#[cfg(target_os = "linux")]
mod tune;
#[cfg(target_os = "linux")]
mod tunnel;
#[cfg(target_os = "linux")]
mod wake;
#[cfg(target_os = "linux")]
mod wifi;

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "linux")]
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

#[cfg(target_os = "linux")]
pub fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
fn install_signal_handlers() {
    // SAFETY: sigaction struct is POD and handle_termination_signal only writes an AtomicBool.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_termination_signal as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        // Leave sa_flags = 0 (no SA_RESTART) so blocking accept/poll/read wake with EINTR.
        sa.sa_flags = 0;
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("a7c-airdrop is built for Linux (Sony ILCE-7C armv7-unknown-linux-musleabi).");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn set_oom_expendable() {
    // Sony ILCE-7C has only 128 MiB RAM and 0 swap: make sure Linux OOM killer would
    // always sacrifice a7c-airdrop instead of Sony's im.elf (which triggers a full camera reboot).
    if std::fs::write("/proc/self/oom_score_adj", b"1000\n").is_err() {
        let _ = std::fs::write("/proc/self/oom_adj", b"15\n");
    }
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use airdrop::ChannelMode;
    use anyhow::{bail, ensure, Context};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use tunnel::TunnelKind;

    install_signal_handlers();
    set_oom_expendable();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return Ok(());
    }

    let subcmd = args[0].as_str();
    let mut iface = wifi::default_iface().to_string();
    let mut channel = ChannelMode::Auto;
    let mut manage_wifi = true;
    let mut camera_name = "Sony a7C".to_string();
    let mut tunnel_kind = TunnelKind::Tun;
    let mut ble_wake = true;
    let mut bt_port = "/dev/ttyBT".to_string();
    let mut search_secs: u64 = 45;
    let mut target = "auto".to_string();
    let mut files: Vec<PathBuf> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--iface" => {
                i += 1;
                iface = args.get(i).context("--iface requires value")?.clone();
            }
            "--channel" => {
                i += 1;
                let v = args.get(i).context("--channel requires auto|6|44|149")?;
                channel = match v.as_str() {
                    "auto" => ChannelMode::Auto,
                    other => {
                        let ch: u8 = other.parse().context("invalid --channel value")?;
                        ensure!(
                            matches!(ch, 6 | 44 | 149),
                            "unsupported channel {ch} (expected auto, 6, 44, or 149)"
                        );
                        ChannelMode::Fixed(ch)
                    }
                };
            }
            "--no-wifi-manage" => {
                manage_wifi = false;
            }
            "--name" => {
                i += 1;
                camera_name = args.get(i).context("--name requires value")?.clone();
            }
            "--tunnel" => {
                i += 1;
                let v = args.get(i).context("--tunnel requires tun|sit")?;
                tunnel_kind = match v.as_str() {
                    "tun" => TunnelKind::Tun,
                    "sit" => TunnelKind::Sit,
                    other => bail!("invalid --tunnel value '{other}', expected tun or sit"),
                };
            }
            "--no-ble" => {
                ble_wake = false;
            }
            "--bt-port" => {
                i += 1;
                bt_port = args.get(i).context("--bt-port requires value")?.clone();
            }
            "--seconds" => {
                i += 1;
                search_secs = args
                    .get(i)
                    .context("--seconds requires integer")?
                    .parse()
                    .context("invalid --seconds integer")?;
                ensure!(search_secs > 0, "--seconds must be >= 1");
            }
            "--to" => {
                i += 1;
                target = args
                    .get(i)
                    .context("--to requires receiver name or 'auto'")?
                    .clone();
            }
            other if other.starts_with('-') => {
                bail!("unknown flag: {other}");
            }
            path => {
                files.push(PathBuf::from(path));
            }
        }
        i += 1;
    }

    match subcmd {
        "daemon" => daemon::run(daemon::DaemonConfig {
            iface,
            default_channel: channel,
            manage_wifi,
            camera_name,
            tunnel: tunnel_kind,
            ble_wake,
            bt_port,
            search_secs,
        }),
        "probe" => {
            let ch = match channel {
                ChannelMode::Auto => 149,
                ChannelMode::Fixed(c) => c,
            };
            let _wifi = if manage_wifi {
                let w = wifi::WifiSession::ensure_up(&iface)?;
                w.configure_awdl_channel(ch)?;
                Some(w)
            } else {
                None
            };
            run_probe(&iface, ch, tunnel_kind)
        }
        "wake-test" => {
            eprintln!(
                "[wake-test] Broadcasting BLE AirDrop wake on {bt_port} for {search_secs}s..."
            );
            let _w = wake::Wake::start(Some(&bt_port));
            let deadline = Instant::now() + Duration::from_secs(search_secs);
            while Instant::now() < deadline && !shutdown_requested() {
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!("[wake-test] Done.");
            Ok(())
        }
        "browse" => {
            let opts = airdrop::Options {
                iface,
                channel,
                manage_wifi,
                camera_name,
                tunnel: tunnel_kind,
                ble_wake,
                bt_port,
                search_secs,
            };
            let found = airdrop::browse(&opts)?;
            println!("=== Discovered {} AirDrop receiver(s) ===", found.len());
            for dev in found {
                println!("  {}  ({})", dev.name, dev.mac);
            }
            Ok(())
        }
        "send" => {
            if files.is_empty() {
                bail!("send requires at least one file path");
            }
            let opts = airdrop::Options {
                iface,
                channel,
                manage_wifi,
                camera_name,
                tunnel: tunnel_kind,
                ble_wake,
                bt_port,
                search_secs,
            };
            airdrop::send_files(&opts, &target, &files)
        }
        other => {
            bail!("unknown subcommand '{other}' (expected: daemon, probe, browse, send, wake-test)")
        }
    }
}

#[cfg(target_os = "linux")]
fn run_probe(iface: &str, channel: u8, tunnel_kind: tunnel::TunnelKind) -> anyhow::Result<()> {
    eprintln!("[probe] Opening Broadcom radio on {iface} (ch {channel})...");
    let mut r = radio::Radio::open(iface, channel)?;
    eprintln!(
        "[probe] PASS: Radio opened! own MAC = {}, channel = {}, nl80211 REGISTER_FRAME OK",
        r.own(),
        r.channel()
    );

    let mut test_frame = vec![0u8; 24];
    test_frame[0] = 0xd0;
    test_frame[4..10].copy_from_slice(&[0xff; 6]);
    test_frame[10..16].copy_from_slice(&r.own().0);
    test_frame[16..22].copy_from_slice(&owly_awdl::BSSID.0);
    test_frame.extend_from_slice(&[127, 0x00, 0x17, 0xf2, 0x08, 0x10, 0x00, 0x00]);
    match r.send_action(&test_frame) {
        Ok(()) => eprintln!("[probe] PASS: Broadcom SIOCDEVPRIVATE actframe ioctl succeeded!"),
        Err(err) => eprintln!("[probe] WARN: actframe ioctl returned error: {err}"),
    }

    eprintln!("[probe] Testing IPv6 tunnel ({tunnel_kind:?})...");
    let t = tunnel::Tunnel::open(tunnel_kind, r.own())?;
    eprintln!(
        "[probe] PASS: Tunnel awdl0 created! ifindex = {}, link-local = {}",
        t.index(),
        r.own().link_local()
    );

    eprintln!("[probe] Listening 3s for any incoming Apple AWDL Action frames...");
    let start = std::time::Instant::now();
    let mut rx_act = 0u32;
    let mut rx_data = 0u32;
    while start.elapsed() < std::time::Duration::from_secs(3) && !shutdown_requested() {
        if r.action()?.is_some() {
            rx_act += 1;
        }
        if r.frame()?.is_some() {
            rx_data += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    eprintln!("[probe] 3s listen done: rx_action={rx_act}, rx_data={rx_data}");
    Ok(())
}

#[cfg(target_os = "linux")]
fn print_usage() {
    eprintln!(
        "a7c-airdrop - Native Apple AirDrop Engine & Daemon for Sony ILCE-7C\n\
         \n\
         USAGE:\n\
           a7c-airdrop daemon [--iface wlan0] [--channel auto|6|44|149] [--no-wifi-manage] [--no-ble] [--tunnel tun|sit] [--name \"Sony a7C\"]\n\
           a7c-airdrop probe [--channel auto|6|44|149] [--tunnel tun|sit] [--no-wifi-manage]\n\
           a7c-airdrop browse [--channel auto|6|44|149] [--seconds 30] [--no-ble]\n\
           a7c-airdrop send [--channel auto|6|44|149] [--to auto|<name>] [--seconds 45] <file1> [file2 ...]\n\
           a7c-airdrop wake-test [--seconds 10] [--bt-port /dev/ttyBT]"
    );
}
