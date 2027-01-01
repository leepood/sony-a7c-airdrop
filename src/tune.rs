//! Dynamic Broadcom TX rate tuner (adapted from GRKit's `tune.rs`).
//! Prevents Broadcom auto-rate from collapsing to 1 Mbps when peers hop off-channel.

use owly_awdl::Time;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Rate {
    Auto,
    Legacy(u8),
    Ht(u8),
    Ht40(u8),
}

const RATES: [(Rate, &str, bool); 7] = [
    (Rate::Auto, "auto", false),
    (Rate::Ht40(7), "ht7_40", true),
    (Rate::Ht(7), "ht7", true),
    (Rate::Ht(6), "ht6", true),
    (Rate::Legacy(54), "54", false),
    (Rate::Legacy(36), "36", false),
    (Rate::Legacy(24), "24", false),
];

const FAST_CUTOFF_5G: usize = 1; // On 5 GHz, lock immediately on auto or ht7_40 (150 Mbps) once >= FAST_THRESHOLD_5G
const FAST_CUTOFF_2G: usize = 4; // On 2.4 GHz, skip 36/24 once any faster rate >= FAST_THRESHOLD_2G
const HT_PROBE: usize = 2;
const FAST_THRESHOLD_5G: f32 = 1000.0;
const FAST_THRESHOLD_2G: f32 = 280.0;
const REPROBE_RATIO: f32 = 0.60; // Never re-probe rates slower than 60% of best working speed
const SETTLE: u64 = 40_000; // Max warmup while pre-switch in-flight packets finish ACKing
const SHORT: u64 = 120_000;
const LONG: u64 = 260_000;
const AWAY: u64 = 40_000;
const LATE: u64 = 150_000;
const BAD: u64 = 1_200_000;
const PROBE_FAIL: u64 = 350_000; // Must span a full 256ms AWDL superframe so off-channel hops never falsely blacklist ht7/54
const PROBE_MISSES: u8 = 2;
const FRESH_ACK: u64 = 15_000;
const AGAIN: u32 = 24;
const BAD_AGAIN: u32 = 6;

pub struct Tuner {
    is_5g: bool,
    rate: usize,
    found: [Option<(f32, u32)>; RATES.len()],
    misses: [u8; RATES.len()],
    pending_probe: Option<usize>,
    trials: u32,
    trial: Option<Trial>,
}

impl Default for Tuner {
    fn default() -> Self {
        Self::new(149, Rate::Auto)
    }
}

struct Trial {
    bytes: u64,
    time: u64,
    started: Time,
    answer: Time,
    arrived: u64,
    left: bool,
    speculative: bool,
    settling: bool,
    ignore_until_bytes: u64,
    settle_until: Time,
}

impl Trial {
    fn new(now: Time, bytes: u64, speculative: bool) -> Self {
        Self {
            bytes,
            time: 0,
            started: now,
            answer: now,
            arrived: bytes,
            left: false,
            speculative,
            settling: false,
            ignore_until_bytes: bytes,
            settle_until: now,
        }
    }

    fn new_switched(now: Time, bytes: u64, in_flight: u64, speculative: bool) -> Self {
        let mut t = Self::new(now, bytes, speculative);
        if in_flight > 0 {
            t.settling = true;
            t.ignore_until_bytes = bytes.saturating_add(in_flight);
            t.settle_until = now.plus(SETTLE);
        }
        t
    }
}

impl Tuner {
    pub fn new(channel: u8, initial: Rate) -> Self {
        let rate = RATES
            .iter()
            .position(|(r, _, _)| *r == initial)
            .unwrap_or(0);
        Self {
            is_5g: channel > 14,
            rate,
            found: [None; RATES.len()],
            misses: [0; RATES.len()],
            pending_probe: None,
            trials: 0,
            trial: None,
        }
    }

    fn fast_cutoff(&self) -> usize {
        if self.is_5g {
            FAST_CUTOFF_5G
        } else {
            FAST_CUTOFF_2G
        }
    }

    fn fast_threshold(&self) -> f32 {
        if self.is_5g {
            FAST_THRESHOLD_5G
        } else {
            FAST_THRESHOLD_2G
        }
    }

    fn already_fast(&self) -> bool {
        let cutoff = self.fast_cutoff();
        let thresh = self.fast_threshold();
        self.found[..=cutoff]
            .iter()
            .any(|f| f.is_some_and(|(s, _)| s >= thresh))
    }

    pub fn look(
        &mut self,
        now: Time,
        bytes: u64,
        in_flight: u64,
        there: bool,
        busy: bool,
    ) -> Option<Rate> {
        if !busy {
            self.trial = None;
            return None;
        }
        let trial = self
            .trial
            .get_or_insert_with(|| Trial::new(now, bytes, false));
        if trial.settling {
            if bytes >= trial.ignore_until_bytes || now >= trial.settle_until {
                trial.bytes = bytes;
                trial.arrived = bytes;
                trial.started = now;
                trial.answer = now;
                trial.time = 0;
                trial.left = false;
                trial.settling = false;
            } else {
                trial.arrived = bytes;
                return None;
            }
        }
        let got_bytes = bytes != trial.arrived;
        if got_bytes {
            let gap = now.since(trial.answer);
            if gap > if trial.left { AWAY } else { LATE } {
                trial.bytes += bytes - trial.arrived;
            } else {
                trial.time += gap;
            }
            (trial.answer, trial.arrived, trial.left) = (now, bytes, false);
        }
        trial.left |= !there;
        if let Some(candidate) = self.pending_probe {
            if there && got_bytes && now.since(trial.answer) <= FRESH_ACK {
                self.pending_probe = None;
                self.rate = candidate;
                self.trial = Some(Trial::new_switched(now, bytes, in_flight, true));
                return Some(RATES[candidate].0);
            }
        }
        if trial.speculative && bytes == trial.bytes && now.since(trial.started) >= PROBE_FAIL {
            let failed = self.rate;
            self.misses[failed] = self.misses[failed].saturating_add(1);
            self.trial = None;
            if self.misses[failed] >= PROBE_MISSES {
                self.trials += 1;
                self.found[failed] = Some((0.0, self.trials));
                if failed == HT_PROBE {
                    for (i, (_, _, ht)) in RATES.iter().enumerate() {
                        if *ht && self.found[i].is_none() {
                            self.found[i] = Some((0.0, self.trials));
                        }
                    }
                }
            }
            let fallback = self.best_working().unwrap_or(0);
            let next_probe = self.next_untested();
            self.pending_probe = next_probe.filter(|&c| c != fallback);
            let new = fallback != self.rate;
            self.rate = fallback;
            if new {
                self.trial = Some(Trial::new_switched(now, bytes, in_flight, false));
            }
            return new.then_some(RATES[fallback].0);
        }
        let bad = now.since(trial.answer) >= BAD;
        if trial.time < if there { LONG } else { SHORT } && !bad {
            return None;
        }
        let speed = if bad || trial.time == 0 {
            0.0
        } else {
            (bytes - trial.bytes) as f32 * 1000.0 / trial.time as f32
        };
        if speed > 0.0 {
            self.misses[self.rate] = 0;
        }
        let fresh = now.since(trial.answer) <= FRESH_ACK;
        self.trial = None;
        self.trials += 1;
        let before = self.found[self.rate].map_or(speed, |(b, _)| b);
        self.found[self.rate] = Some(((before + speed) / 2.0, self.trials));
        if self.rate == HT_PROBE && speed == 0.0 {
            for (i, (_, _, ht)) in RATES.iter().enumerate() {
                if *ht && self.found[i].is_none() {
                    self.found[i] = Some((0.0, self.trials));
                }
            }
        }
        let (rate, speculative) = self.pick_next(there && fresh);
        let new = rate != self.rate;
        self.rate = rate;
        if new {
            self.trial = Some(Trial::new_switched(now, bytes, in_flight, speculative));
        } else if speculative {
            self.trial = Some(Trial::new(now, bytes, true));
        }
        new.then_some(RATES[rate].0)
    }

    fn best_working(&self) -> Option<usize> {
        self.found
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.filter(|(s, _)| *s > 0.0).map(|(s, _)| (i, s)))
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(i, _)| i)
    }

    fn next_untested(&self) -> Option<usize> {
        let already_fast = self.already_fast();
        let cutoff = self.fast_cutoff();
        self.found.iter().enumerate().find_map(|(i, f)| {
            // Skip 40 MHz rates on 2.4 GHz (channel 6 is 20 MHz only)
            if !self.is_5g && matches!(RATES[i].0, Rate::Ht40(_)) {
                return None;
            }
            (f.is_none() && !(already_fast && i > cutoff)).then_some(i)
        })
    }

    fn pick_next(&mut self, confirmed_here: bool) -> (usize, bool) {
        if let Some(candidate) = self.next_untested() {
            if let Some(working) = self.best_working() {
                if confirmed_here {
                    self.pending_probe = None;
                    return (candidate, true);
                }
                self.pending_probe = Some(candidate);
                return (working, false);
            }
            return (candidate, false);
        }
        let found = || {
            self.found
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.map(|v| (i, v)))
        };
        let best_speed = found()
            .map(|(_, (s, _))| s)
            .fold(0.0f32, f32::max);
        let already_fast = self.already_fast();
        let cutoff = self.fast_cutoff();
        let next = if self.trials % AGAIN == 0 {
            let all = self.trials % (AGAIN * BAD_AGAIN) == 0;
            found()
                .filter(|(i, (s, _))| {
                    if already_fast && *i > cutoff {
                        return false;
                    }
                    all || (*s > 0.0 && *s >= best_speed * REPROBE_RATIO)
                })
                .min_by_key(|(_, (_, t))| *t)
                .or_else(|| found().max_by(|(_, a), (_, b)| a.0.total_cmp(&b.0)))
        } else {
            found().max_by(|(_, a), (_, b)| a.0.total_cmp(&b.0))
        };
        (next.map_or(0, |(r, _)| r), false)
    }

    pub fn report(&self) -> String {
        let tried: Vec<_> = RATES
            .iter()
            .zip(&self.found)
            .filter_map(|((_, name, _), f)| Some(format!("{name} {:.0}", (*f)?.0)))
            .collect();
        format!("rates [{}]", tried.join(", "))
    }
}
