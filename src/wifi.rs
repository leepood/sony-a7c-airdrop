//! Self-contained Sony ILCE-7C Broadcom BCM4339 Wi-Fi lifecycle & channel controller.
//!
//! Handles:
//! - Starting/stopping Sony R_WLAN via `/usr/bin/sndcmd.elf --sync 0xA503FB d:0x1000 / d:0x1001`
//! - Switching between Apple AWDL channels 149 (5 GHz CN), 44 (5 GHz JP), and 6 (2.4 GHz)
//! - Setting country code, 20 MHz 5 GHz bandwidth, IBSS cell (`00:25:00:ff:94:73`, 10s beacon),
//!   and Broadcom low-latency TX tuning (`mpc 0`, `PM 0`, `frameburst 1`, `srl 2`, `lrl 2`).

use anyhow::{bail, Result};
use owly_awdl::MacAddr;
use std::{
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const IFACE: &str = "wlan0";
const WL: &str = "/usr/bin/wl";
const IW: &str = "/usr/bin/iw";
const IFCONFIG: &str = "/sbin/ifconfig";
const SNDCMD: &str = "/usr/bin/sndcmd.elf";
const BUSYBOX: &str = "/bin/busybox";

pub const LAST_CH_FILE: &str = "/tmp_network/airdrop/last_ch";
pub const LAST_TARGET_FILE: &str = "/tmp_network/airdrop/last_target";
const RWLAN_OWNED_FILE: &str = "/tmp_network/airdrop/rwlan_owned";

#[derive(Clone, Debug)]
pub struct LastTarget {
    pub mac: Option<MacAddr>,
    pub channel: u8,
    pub devclass: u8,
    pub awdl_name: String,
    pub name: String,
}

pub struct WifiSession {
    iface: String,
    started_by_us: bool,
}

impl WifiSession {
    /// Ensure `wlan0` is up (calling Sony `R_WLAN` IPC `0x1000` if absent).
    pub fn ensure_up(iface: &str) -> Result<Self> {
        let mut started_by_us = Path::new(RWLAN_OWNED_FILE).exists();
        if !iface_exists(iface) {
            eprintln!("[wifi] {iface} absent; starting Sony R_WLAN (0x1000)...");
            if let Some(parent) = Path::new(RWLAN_OWNED_FILE).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(RWLAN_OWNED_FILE, b"1");
            let _ = run_quiet(SNDCMD, &["--sync", "0xA503FB", "d:0x1000"]);
            if !wait_for_iface(iface, Duration::from_secs(5)) {
                eprintln!("[wifi] retrying via Wltestcmd IPC (0x1011)...");
                let _ = run_quiet(SNDCMD, &["--sync", "0xA503FB", "d:0x1011", "d:0x0000", "d:0x0000"]);
                if !wait_for_iface(iface, Duration::from_secs(5)) {
                    let _ = std::fs::remove_file(RWLAN_OWNED_FILE);
                    bail!("{iface} did not appear after Sony R_WLAN start");
                }
            }
            started_by_us = true;
            eprintln!("[wifi] {iface} is up.");
        }

        // Stop any running wpa_supplicant so we have exclusive IBSS control.
        if run_ok(BUSYBOX, &["killall", "wpa_supplicant"]) {
            thread::sleep(Duration::from_millis(150));
        }

        Ok(Self {
            iface: iface.to_string(),
            started_by_us,
        })
    }

    /// Reconfigure `wlan0` into an AWDL IBSS cell on channel 149 (5G), 44 (5G), or 6 (2.4G).
    pub fn configure_awdl_channel(&self, channel: u8) -> Result<()> {
        let (freq, country) = match channel {
            6 => ("2437", None),
            44 => ("5220", Some("JP")),
            149 => ("5745", Some("CN")),
            other => bail!("unsupported AWDL channel {other} (expected 6, 44, or 149)"),
        };

        let _ = run_quiet(IW, &["dev", &self.iface, "ibss", "leave"]);

        if let Some(cc) = country {
            let _ = run_quiet(IFCONFIG, &[&self.iface, "up"]);
            let _ = run_quiet(WL, &["down"]);
            // Set regulatory domain matching the target 5 GHz AWDL channel.
            if !run_ok(WL, &["country", cc]) {
                let _ = run_quiet(WL, &["country", "US"]);
            }
            let _ = run_quiet(WL, &["band", "a"]);
            // Configure WME, 802.11n/ac, A-MPDU, Short GI, and 40 MHz lower-primary (`149l`/`44l`)
            // while wl is down (BCM4339 rejects these once the interface is up).
            let _ = run_quiet(WL, &["wme", "1"]);
            let _ = run_quiet(WL, &["nmode", "1"]);
            let _ = run_quiet(WL, &["ampdu", "1"]);
            let _ = run_quiet(WL, &["ampdu_ba_wsize", "32"]);
            let _ = run_quiet(WL, &["ampdu_mpdu", "32"]);
            let _ = run_quiet(WL, &["sgi_tx", "1"]);
            let _ = run_quiet(WL, &["vhtmode", "1"]);
            let _ = run_quiet(WL, &["bw_cap", "5g", "3"]);
            let _ = run_quiet(WL, &["mimo_bw_cap", "2"]);
            // Primary channel 149 (5745 MHz) + upper 153 -> `149l` (0xd897); ch 44 + upper 48 -> `44l`.
            let chanspec_40 = format!("{channel}l");
            if !run_ok(WL, &["chanspec", &chanspec_40]) {
                let _ = run_quiet(WL, &["vhtmode", "0"]);
                let _ = run_quiet(WL, &["bw_cap", "5g", "1"]);
                let _ = run_quiet(WL, &["mimo_bw_cap", "0"]);
                let chanspec_20 = format!("{channel}/20");
                let _ = run_quiet(WL, &["chanspec", &chanspec_20]);
            }
            let _ = run_quiet(WL, &["up"]);
        } else {
            // 2.4 GHz channel 6: reset band, bandwidth caps, and chanspec cleanly after any 5 GHz attempt.
            let _ = run_quiet(IFCONFIG, &[&self.iface, "up"]);
            let _ = run_quiet(WL, &["down"]);
            let _ = run_quiet(WL, &["band", "auto"]);
            let _ = run_quiet(WL, &["wme", "1"]);
            let _ = run_quiet(WL, &["nmode", "1"]);
            let _ = run_quiet(WL, &["ampdu", "1"]);
            let _ = run_quiet(WL, &["ampdu_ba_wsize", "32"]);
            let _ = run_quiet(WL, &["ampdu_mpdu", "32"]);
            let _ = run_quiet(WL, &["sgi_tx", "1"]);
            let _ = run_quiet(WL, &["bw_cap", "2g", "1"]);
            let _ = run_quiet(WL, &["mimo_bw_cap", "0"]);
            let _ = run_quiet(WL, &["chanspec", "6/20"]);
            let _ = run_quiet(WL, &["up"]);
        }

        let _ = run_quiet(IFCONFIG, &[&self.iface, "down"]);
        let _ = run_quiet(IW, &["dev", &self.iface, "set", "type", "ibss"]);
        if !run_ok(IFCONFIG, &[&self.iface, "up"]) {
            thread::sleep(Duration::from_millis(500));
            if !run_ok(IFCONFIG, &[&self.iface, "up"]) {
                bail!("failed to bring {} up", self.iface);
            }
        }

        let mut refused: Vec<&str> = Vec::new();
        // Disable MPC/PM before IBSS join so BCM4339 does not sleep during join.
        for args in [&["mpc", "0"][..], &["PM", "0"]] {
            if !run_ok(WL, args) {
                refused.push(args[0]);
            }
        }

        let joined = run_ok(
            IW,
            &[
                "dev",
                &self.iface,
                "ibss",
                "join",
                "a7c-awdl",
                freq,
                "fixed-freq",
                "00:25:00:ff:94:73",
                "beacon-interval",
                "10000",
            ],
        ) || run_ok(
            IW,
            &[
                "dev",
                &self.iface,
                "ibss",
                "join",
                "a7c-awdl",
                freq,
                "fixed-freq",
                "00:25:00:ff:94:73",
            ],
        );
        if !joined {
            bail!("iw ibss join failed on ch {channel} ({freq} MHz)");
        }

        // Apply Broadcom low-latency TX tuning after IBSS join.
        // srl/lrl=2 prevents TX FIFO clogging and rate collapse when iPhone/Mac hop off-channel.
        for args in [
            &["frameburst", "1"][..],
            &["rtsthresh", "2347"],
            &["fragthresh", "2346"],
            &["srl", "2"],
            &["lrl", "2"],
            &["bi", "10000"],
        ] {
            if !run_ok(WL, args) {
                refused.push(args[0]);
            }
        }

        // Sony's default bcm4339_L_L NVRAM caps 5 GHz TX power at 5 dBm (3 mW), causing macOS
        // AppleBCMWLAN (`extractVersionTlvForLegacyPeerProcessing`) to reject the camera as
        // "outside bubble" (< -67 dBm) even at desk range. Use 15 dBm for fast 6 Mbps Action
        // frame discovery, then step down to linear 13 dBm (or A7C_TXPWR_XFER) for bulk 64-QAM.
        if channel > 14 {
            set_tx_power_dbm(disc_tx_power_dbm());
        } else {
            set_tx_power_dbm(None);
        }

        let actual = read_cmd_stdout(WL, &["chanspec"]).unwrap_or_default();
        if refused.is_empty() {
            eprintln!(
                "[wifi] IBSS ready on ch {channel} ({freq} MHz), wl chanspec={}",
                actual.trim()
            );
        } else {
            eprintln!(
                "[wifi] IBSS ready on ch {channel} ({freq} MHz), wl chanspec={}, refused={:?}",
                actual.trim(),
                refused
            );
        }
        Ok(())
    }
}

impl Drop for WifiSession {
    fn drop(&mut self) {
        let _ = run_quiet(WL, &["txpwr1", "-1"]);
        let _ = run_quiet(IW, &["dev", &self.iface, "ibss", "leave"]);
        let _ = run_quiet(IFCONFIG, &[&self.iface, "down"]);
        if self.started_by_us {
            eprintln!("[wifi] Stopping Sony R_WLAN (0x1001)...");
            let _ = run_quiet(SNDCMD, &["--sync", "0xA503FB", "d:0x1001"]);
            let _ = std::fs::remove_file(RWLAN_OWNED_FILE);
        }
    }
}

pub fn load_cached_channel() -> Option<u8> {
    if let Some(t) = load_last_target() {
        if t.channel == 44 || t.channel == 149 {
            return Some(t.channel);
        }
    }
    let txt = std::fs::read_to_string(LAST_CH_FILE).ok()?;
    match txt.trim().parse::<u8>().ok()? {
        ch @ (44 | 149) => Some(ch),
        _ => None,
    }
}

pub fn save_cached_channel(ch: u8) {
    // Only cache fast 5 GHz channels so a temporary 2.4 GHz fallback never sticks.
    if ch != 44 && ch != 149 {
        return;
    }
    if let Some(parent) = Path::new(LAST_CH_FILE).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(LAST_CH_FILE, format!("{ch}\n"));
}

fn parse_mac_str(s: &str) -> Option<MacAddr> {
    let mut b = [0u8; 6];
    let mut i = 0;
    for part in s.split(':') {
        if i >= 6 {
            return None;
        }
        b[i] = u8::from_str_radix(part, 16).ok()?;
        i += 1;
    }
    if i == 6 { Some(MacAddr(b)) } else { None }
}

/// Load last successful AirDrop receiver cache (`mac\tch\tdevclass\tawdl_name\tdisplay_name`).
pub fn load_last_target() -> Option<LastTarget> {
    let txt = std::fs::read_to_string(LAST_TARGET_FILE).ok()?;
    let line = txt.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let mut parts = line.splitn(5, '\t');
    let mac_s = parts.next()?.trim();
    let ch_s = parts.next()?.trim();
    let cls_s = parts.next()?.trim();
    let awdl_s = parts.next()?.trim();
    let name_s = parts.next()?.trim();
    if name_s.is_empty() {
        return None;
    }
    let mac = parse_mac_str(mac_s);
    let channel = match ch_s.parse::<u8>().ok().unwrap_or(0) {
        c @ (44 | 149) => c,
        _ => 0,
    };
    let devclass = cls_s.parse::<u8>().ok().unwrap_or(0);
    Some(LastTarget {
        mac,
        channel,
        devclass,
        awdl_name: awdl_s.to_string(),
        name: name_s.to_string(),
    })
}

/// Persist last successful AirDrop receiver atomically in `/tmp_network/airdrop/last_target`.
pub fn save_last_target(target: &LastTarget) {
    if target.name.trim().is_empty() {
        return;
    }
    if let Some(parent) = Path::new(LAST_TARGET_FILE).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let ch = if target.channel == 44 || target.channel == 149 {
        target.channel
    } else {
        0
    };
    let mac_s = target.mac.map(|m| m.to_string()).unwrap_or_default();
    let clean_awdl = target.awdl_name.replace(['\t', '\r', '\n'], " ");
    let clean_name = target.name.replace(['\t', '\r', '\n'], " ");
    let body = format!("{mac_s}\t{ch}\t{}\t{clean_awdl}\t{clean_name}\n", target.devclass);
    let tmp = format!("{LAST_TARGET_FILE}.tmp");
    if std::fs::write(&tmp, body.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, LAST_TARGET_FILE);
    }
}

/// Ordered candidate channels for auto-detection: cached first (if any), then 149 -> 44 -> 6.
pub fn auto_channel_order() -> Vec<u8> {
    let mut order = Vec::with_capacity(3);
    if let Some(last) = load_cached_channel() {
        order.push(last);
    }
    for ch in [149u8, 44, 6] {
        if !order.contains(&ch) {
            order.push(ch);
        }
    }
    order
}

fn iface_exists(iface: &str) -> bool {
    Path::new(&format!("/sys/class/net/{iface}")).exists()
}

fn wait_for_iface(iface: &str, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if iface_exists(iface) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

fn run_quiet(bin: &str, args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

fn run_ok(bin: &str, args: &[&str]) -> bool {
    run_quiet(bin, args).is_ok_and(|s| s.success())
}

fn read_cmd_stdout(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn default_iface() -> &'static str {
    IFACE
}

fn parse_env_txpwr(var: &str, default: Option<u8>) -> Option<u8> {
    match std::env::var(var) {
        Ok(val) => {
            let t = val.trim();
            if t.eq_ignore_ascii_case("auto") || t == "0" || t.eq_ignore_ascii_case("off") {
                None
            } else {
                t.parse::<u8>().ok().filter(|&d| (4..=20).contains(&d)).or(default)
            }
        }
        Err(_) => default,
    }
}

/// 5 GHz TX power during AWDL discovery & `/Ask` (default 15 dBm; override via `A7C_TXPWR_DISC`).
pub fn disc_tx_power_dbm() -> Option<u8> {
    parse_env_txpwr("A7C_TXPWR_DISC", Some(15))
}

/// 5 GHz TX power during bulk `/Upload` transfer (default 13 dBm; override via `A7C_TXPWR_XFER`).
pub fn xfer_tx_power_dbm() -> Option<u8> {
    parse_env_txpwr("A7C_TXPWR_XFER", Some(13))
}

/// Set Broadcom `txpwr1` override (`Some(dbm)`) or restore calibrated default (`None` -> `-1`).
pub fn set_tx_power_dbm(dbm: Option<u8>) {
    let ok = match dbm {
        Some(d) => {
            let s = d.to_string();
            run_ok(WL, &["txpwr1", "-o", "-d", &s])
        }
        None => run_ok(WL, &["txpwr1", "-1"]),
    };
    if ok {
        match dbm {
            Some(d) => eprintln!("[wifi] txpwr1 set to {d} dBm (override on)"),
            None => eprintln!("[wifi] txpwr1 restored to NVRAM default"),
        }
    }
}
