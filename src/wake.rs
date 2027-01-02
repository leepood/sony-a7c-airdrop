//! BLE AirDrop sender wake-up advertisement via Sony ILCE-7C Bluetooth UART (`/dev/ttyBT`).
//!
//! Sends raw HCI H4 LE Advertising commands (`0x2006`, `0x2008`, `0x200a`) to wake nearby
//! Apple devices so they bring up their AWDL receiver.

use owly_airdrop::proto::ble::Advert;
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const DEFAULT_PORT: &str = "/dev/ttyBT";
const HCI_LE_SET_ADV_PARAMS: u16 = 0x2006;
const HCI_LE_SET_ADV_DATA: u16 = 0x2008;
const HCI_LE_SET_ADV_ENABLE: u16 = 0x200a;

const STEP: Duration = Duration::from_millis(40);
const AGAIN: Duration = Duration::from_secs(12);
const PAUSE: Duration = Duration::from_secs(6);
const WITHOUT_PAUSE: u8 = 5;
const WRITE_POLL_TIMEOUT_MS: i32 = 100;
const WRITE_DEADLINE: Duration = Duration::from_millis(250);

/// Fast 30 ms interval (`0x0030` * 0.625 ms) across all 3 BLE advertising channels for initial wake burst.
const FAST_PARAMS: [u8; 15] = [0x30, 0, 0x30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7, 0];
/// Steady 100 ms interval (`0x00a0` * 0.625 ms) across all 3 BLE advertising channels for refresh beacons.
const SENDER_PARAMS: [u8; 15] = [0xa0, 0, 0xa0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7, 0];

#[derive(Default)]
struct PortState {
    stopped: bool,
    adv_active: bool,
    file: Option<File>,
}

#[derive(Default)]
struct State {
    hold: AtomicBool,
    stopped: AtomicBool,
    end: AtomicBool,
    port: Mutex<PortState>,
}

pub struct Wake {
    port_path: String,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

impl Wake {
    pub fn start(port_path: Option<&str>) -> Self {
        let port = port_path.unwrap_or(DEFAULT_PORT).to_string();
        let port_for_thread = port.clone();
        let state = Arc::new(State::default());
        let shared = Arc::clone(&state);

        let thread = std::thread::Builder::new()
            .name("ble-wake".into())
            .stack_size(256 * 1024)
            .spawn(move || {
            let ended = || shared.end.load(SeqCst);
            let stopped = || shared.stopped.load(SeqCst);
            let sleep = |dur: Duration| {
                let steps = (dur.as_millis() / STEP.as_millis()).max(1);
                for _ in 0..steps {
                    if ended() || stopped() {
                        break;
                    }
                    std::thread::sleep(STEP);
                }
            };
            let mut number: u8 = 0;
            while !ended() {
                if !shared.hold.load(SeqCst) && !stopped() {
                    if let Err(err) = advertise(&shared, &port_for_thread, number, &sleep) {
                        if number == 0 {
                            eprintln!("[wake] BLE HCI write to {port_for_thread} failed: {err}");
                        }
                    } else if number == 0 {
                        eprintln!("[wake] Sent Apple AirDrop BLE wake beacon on {port_for_thread}");
                    }
                    number = number.wrapping_add(1);
                }
                if ended() {
                    break;
                }
                // Sleep in STEP increments until AGAIN elapses or ended().
                let steps = (AGAIN.as_millis() / STEP.as_millis()).max(1);
                for _ in 0..steps {
                    if ended() {
                        break;
                    }
                    std::thread::sleep(STEP);
                }
            }
        });

        Self {
            port_path: port,
            state,
            thread: thread.ok(),
        }
    }

    /// Pause periodic beacon refreshes while keeping the current wake beacon steady (e.g. during `/Ask`).
    pub fn hold(&self) {
        self.state.hold.store(true, SeqCst);
    }

    /// Silence BLE advertising immediately (e.g. once `/Upload` starts to eliminate 2.4 GHz coex).
    pub fn stop(&self) {
        self.state.hold.store(true, SeqCst);
        self.state.stopped.store(true, SeqCst);
        silence_and_close(&self.state, &self.port_path);
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        self.state.end.store(true, SeqCst);
        self.state.stopped.store(true, SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // Disable our temporary AirDrop LE advertisement and release UART handle cleanly.
        silence_and_close(&self.state, &self.port_path);
    }
}

fn advertise(
    state: &State,
    port_path: &str,
    number: u8,
    sleep: &dyn Fn(Duration),
) -> io::Result<()> {
    let abort = || state.end.load(SeqCst) || state.stopped.load(SeqCst);
    if abort() {
        return Ok(());
    }
    send_hci(state, port_path, HCI_LE_SET_ADV_ENABLE, &[0])?;
    if number >= WITHOUT_PAUSE {
        sleep(PAUSE);
        if abort() {
            return Ok(());
        }
    }
    std::thread::sleep(STEP);
    if abort() {
        return Ok(());
    }
    let params = if number == 0 {
        &FAST_PARAMS
    } else {
        &SENDER_PARAMS
    };
    send_hci(state, port_path, HCI_LE_SET_ADV_PARAMS, params)?;
    std::thread::sleep(STEP);
    if abort() {
        return Ok(());
    }
    send_hci(state, port_path, HCI_LE_SET_ADV_DATA, &sender_payload(number))?;
    std::thread::sleep(STEP);
    if abort() {
        return Ok(());
    }
    send_hci(state, port_path, HCI_LE_SET_ADV_ENABLE, &[1])?;
    Ok(())
}

fn sender_payload(number: u8) -> [u8; 32] {
    let advert = Advert::anonymous([0x41, 0x37, number]).manufacturer_data();
    let mut field = vec![advert.len() as u8 + 3, 0xff, 0x4c, 0x00];
    field.extend(advert);
    let mut bytes = vec![2, 1, 6];
    bytes.extend(field);
    let mut out = [0u8; 32];
    out[0] = bytes.len() as u8;
    out[1..=bytes.len()].copy_from_slice(&bytes);
    out
}

fn silence_and_close(state: &State, port_path: &str) {
    let mut guard = state.port.lock().unwrap_or_else(|e| e.into_inner());
    guard.stopped = true;
    if guard.adv_active {
        guard.adv_active = false;
        let mut pkt = [0u8; 5];
        pkt[0] = 0x01;
        pkt[1..3].copy_from_slice(&HCI_LE_SET_ADV_ENABLE.to_le_bytes());
        pkt[3] = 1;
        pkt[4] = 0;
        if guard.file.is_none() {
            guard.file = open_port(port_path).ok();
        }
        if let Some(ref mut file) = guard.file {
            let _ = write_all_polled(file, &pkt);
        }
    }
    guard.file = None;
}

fn send_hci(state: &State, port_path: &str, opcode: u16, params: &[u8]) -> io::Result<()> {
    debug_assert!(params.len() <= 36);
    let mut pkt = [0u8; 40];
    pkt[0] = 0x01; // H4 HCI Command packet
    pkt[1..3].copy_from_slice(&opcode.to_le_bytes());
    pkt[3] = params.len() as u8;
    pkt[4..4 + params.len()].copy_from_slice(params);
    let slice = &pkt[..4 + params.len()];

    let mut guard = state
        .port
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.stopped {
        return Ok(());
    }
    if guard.file.is_none() {
        guard.file = Some(open_port(port_path)?);
    }
    let file = guard.file.as_mut().unwrap();
    if let Err(err) = write_all_polled(file, slice) {
        // Drop potentially broken fd so a subsequent call reopens cleanly.
        guard.file = None;
        return Err(err);
    }
    if opcode == HCI_LE_SET_ADV_ENABLE {
        guard.adv_active = params.first().copied().unwrap_or(0) != 0;
    }
    Ok(())
}

/// Write an entire H4 HCI packet without `O_NONBLOCK` partial-packet truncation.
fn write_all_polled(file: &mut File, data: &[u8]) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let deadline = Instant::now() + WRITE_DEADLINE;
    let mut off = 0usize;
    while off < data.len() {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: pfd is a valid single pollfd struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, WRITE_POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for BT UART POLLOUT",
                ));
            }
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "BT UART poll error/hangup",
            ));
        }
        match file.write(&data[off..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "BT UART zero-byte write",
                ));
            }
            Ok(n) => off += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(e);
                }
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn open_port(path: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)?;
    // Ensure raw output so 0x0a isn't mangled into \r\n (only touch termios if OPOST is set).
    // SAFETY: termios is POD and file fd is valid.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(file.as_raw_fd(), &mut t) == 0 && (t.c_oflag & libc::OPOST) != 0 {
            libc::cfmakeraw(&mut t);
            let _ = libc::tcsetattr(file.as_raw_fd(), libc::TCSANOW, &t);
        }
    }
    Ok(file)
}
