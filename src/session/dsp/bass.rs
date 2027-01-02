//! Smooth 100 Hz low-shelf bass boost (0..=100% -> 0..=10 dB) with denormal protection.
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/bass.rs`.

use std::f64::consts::{FRAC_1_SQRT_2, TAU};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const HZ: f64 = 100.0;
const MAX_DB: f64 = 10.0;
const RAMP_MS: u32 = 150;
const BLOCK: u32 = 32;
const NOT_DENORMAL: f64 = 1e-20;
const ANEW: u32 = 0x80;

/// Lock-free bass boost control shared with the audio output thread.
#[derive(Default)]
pub struct BassParams(AtomicU32);

impl BassParams {
    pub fn set(&self, amount: u8) {
        self.set_over(amount, RAMP_MS, false);
    }

    pub fn set_over(&self, amount: u8, over_ms: u32, anew: bool) {
        let amount = u32::from(amount.min(100));
        let now = self.0.load(Ordering::Relaxed);
        if anew || (now & 0x7f) != amount {
            self.0.store(
                amount | (!now & ANEW) | (over_ms.min(0xffff) << 16),
                Ordering::Relaxed,
            );
        }
    }

    pub fn get(&self) -> u8 {
        (self.0.load(Ordering::Relaxed) & 0x7f) as u8
    }
}

pub struct Bass {
    params: Arc<BassParams>,
    rate: f64,
    seen: u32,
    from: f64,
    target: f64,
    step: u32,
    steps: u32,
    db: f64,
    at: u32,
    coefs: [f64; 5],
    state: Vec<[f64; 2]>,
    active: bool,
}

impl Bass {
    pub fn new(params: Arc<BassParams>, rate: u32, channels: u16) -> Self {
        let mut bass = Self {
            params,
            rate: f64::from(rate.max(1)),
            seen: 0,
            from: 0.0,
            target: 0.0,
            step: 0,
            steps: 0,
            db: 0.0,
            at: 0,
            coefs: [1.0, 0.0, 0.0, 0.0, 0.0],
            state: vec![[0.0; 2]; channels.max(1) as usize],
            active: false,
        };
        let initial = bass.params.0.load(Ordering::Relaxed);
        bass.read(initial);
        bass.step = bass.steps;
        bass.db = bass.target;
        bass.design();
        bass
    }

    fn read(&mut self, params: u32) {
        self.seen = params;
        self.from = self.db;
        self.target = f64::from(params & 0x7f) / 100.0 * MAX_DB;
        self.step = 0;
        let ms = f64::from((params >> 16).max(RAMP_MS));
        self.steps = if (self.target - self.from).abs() < f64::EPSILON {
            0
        } else {
            (ms / 1000.0 * self.rate / f64::from(BLOCK)).ceil() as u32
        };
        self.active |= self.target != 0.0;
    }

    fn design(&mut self) {
        let a = 10f64.powf(self.db / 40.0);
        let (sin, cos) = (TAU * HZ / self.rate).sin_cos();
        let slope = 2.0 * a.sqrt() * sin * FRAC_1_SQRT_2;
        let (up, down) = (a + 1.0, a - 1.0);
        let a0 = up + down * cos + slope;
        self.coefs = [
            a * (up - down * cos + slope),
            2.0 * a * (down - up * cos),
            a * (up - down * cos - slope),
            -2.0 * (down + up * cos),
            up + down * cos - slope,
        ]
        .map(|c| c / a0);
    }

    pub fn is_active(&self) -> bool {
        self.active || (self.params.0.load(Ordering::Relaxed) & 0x7f) != 0
    }

    /// Processes one frame in place. Returns `false` when completely idle/bypassed.
    pub fn process(&mut self, frame: &mut [f32]) -> bool {
        let params = self.params.0.load(Ordering::Relaxed);
        if params != self.seen {
            self.read(params);
        }
        if !self.active {
            return false;
        }
        if self.at == 0 {
            if self.step < self.steps {
                self.step += 1;
                self.db = self.from
                    + (self.target - self.from) * (f64::from(self.step) / f64::from(self.steps));
                self.design();
            } else if self.db == 0.0 && self.state.iter().flatten().all(|d| d.abs() < 1e-7) {
                self.state.fill([0.0; 2]);
                self.active = false;
                return false;
            }
        }
        self.at = (self.at + 1) % BLOCK;
        let [b0, b1, b2, a1, a2] = self.coefs;
        for (s, d) in frame.iter_mut().zip(&mut self.state) {
            let x = f64::from(*s) + NOT_DENORMAL;
            let y = b0 * x + d[0];
            *d = [b1 * x - a1 * y + d[1], b2 * x - a2 * y];
            *s = y as f32;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boosts_lows_and_leaves_highs_flat() {
        let rate = 48_000;
        let level = |hz: f32| {
            let params = Arc::new(BassParams::default());
            params.set(100);
            let mut bass = Bass::new(params, rate, 2);
            let peak = (0..rate).fold(0.0f32, |acc, n| {
                let s = (n as f32 * std::f32::consts::TAU * hz / rate as f32).sin() * 0.25;
                let mut frame = [s, s];
                assert!(bass.process(&mut frame));
                if n > rate / 2 {
                    acc.max(frame[0].abs())
                } else {
                    acc
                }
            });
            20.0 * (peak / 0.25).log10()
        };
        assert!((level(20.0) - MAX_DB as f32).abs() < 0.3);
        assert!(level(2_000.0).abs() < 0.15);
    }

    #[test]
    fn bypasses_when_zero() {
        let params = Arc::new(BassParams::default());
        let mut bass = Bass::new(params, 48_000, 2);
        let mut frame = [0.25, -0.25];
        assert!(!bass.process(&mut frame));
        assert_eq!(frame, [0.25, -0.25]);
    }
}
