//! Dattorro plate reverb with smooth mix gliding, wet low-cut, and zero-cost idle bypass.
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/reverb.rs`.

use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const PLATE_RATE: f64 = 29_761.0;
const DIFFUSERS: [(usize, f32); 4] = [(142, 0.75), (107, 0.75), (379, 0.625), (277, 0.625)];
const HALVES: [[usize; 4]; 2] = [[672, 4453, 1800, 3720], [908, 4217, 2656, 3163]];
const DRIFT: f32 = 12.0;
const DRIFT_HZ: [f32; 2] = [0.53, 0.71];
const TAPS: [[(usize, usize, usize, f32); 7]; 2] = [
    [
        (1, 1, 266, 1.0),
        (1, 1, 2974, 1.0),
        (1, 2, 1913, -1.0),
        (1, 3, 1996, 1.0),
        (0, 1, 1990, -1.0),
        (0, 2, 187, -1.0),
        (0, 3, 1066, -1.0),
    ],
    [
        (0, 1, 353, 1.0),
        (0, 1, 3627, 1.0),
        (0, 2, 1228, -1.0),
        (0, 3, 2673, 1.0),
        (1, 1, 2111, -1.0),
        (1, 2, 335, -1.0),
        (1, 3, 121, -1.0),
    ],
];
const BANDWIDTH: f32 = 0.72;
const WET_LOW_CUT: f32 = 180.0;
const MAX_PRE_MS: f32 = 38.0;
const NOT_DENORMAL: f32 = 1e-20;
const MAX_WET: f32 = 0.6;
const DRY_DIP: f32 = 0.25;
const RAMP_MS: f32 = 50.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomSize {
    #[default]
    Room,
    Hall,
    BigHall,
}

impl RoomSize {
    pub const ALL: [Self; 3] = [Self::Room, Self::Hall, Self::BigHall];

    fn shape(self, rate: f32) -> Shape {
        let (decay, damping, pre_ms, gain) = match self {
            Self::Room => (0.2, 0.45, 8.0, 0.57),
            Self::Hall => (0.44, 0.32, 22.0, 0.6),
            Self::BigHall => (0.64, 0.26, MAX_PRE_MS, 0.62),
        };
        Shape {
            decay,
            damping,
            pre: (pre_ms / 1000.0 * rate) as usize,
            gain,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    decay: f32,
    damping: f32,
    pre: usize,
    gain: f32,
}

#[derive(Default)]
pub struct ReverbParams(AtomicU32);

impl ReverbParams {
    pub fn set(&self, amount: u8, room: RoomSize) {
        let bits = u32::from(amount.min(100)) | ((room as u32) << 8);
        self.0.store(bits, Ordering::Relaxed);
    }

    pub fn get(&self) -> (u8, RoomSize) {
        let bits = self.0.load(Ordering::Relaxed);
        let room = RoomSize::ALL
            .get(((bits >> 8) & 0xff) as usize)
            .copied()
            .unwrap_or_default();
        ((bits & 0x7f) as u8, room)
    }
}

struct Line {
    buf: Vec<f32>,
    at: usize,
    len: usize,
}

impl Line {
    fn new(len: usize, spare: usize) -> Self {
        let len = len.max(1);
        Self {
            buf: vec![0.0; (len + spare + 1).next_power_of_two()],
            at: 0,
            len,
        }
    }

    fn push(&mut self, v: f32) {
        self.at = self.at.wrapping_sub(1) & (self.buf.len() - 1);
        self.buf[self.at] = v;
    }

    fn get(&self, n: usize) -> f32 {
        self.buf[(self.at + n) & (self.buf.len() - 1)]
    }

    fn get_frac(&self, n: f32) -> f32 {
        let n = n.max(0.0);
        let i = n as usize;
        let t = n - i as f32;
        self.get(i) + (self.get(i + 1) - self.get(i)) * t
    }

    fn last(&self) -> f32 {
        self.get(self.len - 1)
    }
}

struct Diffuser {
    line: Line,
    g: f32,
}

impl Diffuser {
    fn new(len: usize, spare: usize, g: f32) -> Self {
        Self {
            line: Line::new(len, spare),
            g,
        }
    }

    fn run(&mut self, x: f32) -> f32 {
        let delayed = self.line.last();
        self.smear(x, delayed)
    }

    fn run_drifting(&mut self, x: f32, swing: f32) -> f32 {
        let delayed = self.line.get_frac((self.line.len - 1) as f32 + swing);
        self.smear(x, delayed)
    }

    fn smear(&mut self, x: f32, delayed: f32) -> f32 {
        let v = x - self.g * delayed + NOT_DENORMAL;
        self.line.push(v);
        delayed + self.g * v
    }
}

struct Plate {
    pre: Line,
    bw: f32,
    diffusers: [Diffuser; 4],
    ap1: [Diffuser; 2],
    d1: [Line; 2],
    lp: [f32; 2],
    ap2: [Diffuser; 2],
    d2: [Line; 2],
    taps: [[(usize, usize, usize, f32); 7]; 2],
    phase: [f32; 2],
    drift: f32,
    drift_step: [f32; 2],
    low_cut_a: f32,
    wet_lp: [f32; 2],
}

impl Plate {
    fn new(rate: f32) -> Self {
        let scale = f64::from(rate) / PLATE_RATE;
        let scaled = |n: usize| ((n as f64 * scale).round() as usize).max(1);
        let drift = (DRIFT as f64 * scale) as f32;
        let spare = drift.ceil() as usize + 2;
        let pre_len = (MAX_PRE_MS / 1000.0 * rate).ceil() as usize + 2;
        let diffusers =
            std::array::from_fn(|i| Diffuser::new(scaled(DIFFUSERS[i].0), 0, DIFFUSERS[i].1));
        let ap1 = std::array::from_fn(|h| Diffuser::new(scaled(HALVES[h][0]) + spare, spare, 0.7));
        let d1 = std::array::from_fn(|h| Line::new(scaled(HALVES[h][1]), 0));
        let ap2 = std::array::from_fn(|h| Diffuser::new(scaled(HALVES[h][2]), 0, 0.5));
        let d2 = std::array::from_fn(|h| Line::new(scaled(HALVES[h][3]), 0));
        let taps = TAPS.map(|side| side.map(|(h, st, off, sign)| (h, st, scaled(off), sign)));
        let low_cut_a = (-TAU * WET_LOW_CUT / rate).exp();
        Self {
            pre: Line::new(pre_len, 0),
            bw: 0.0,
            diffusers,
            ap1,
            d1,
            lp: [0.0; 2],
            ap2,
            d2,
            taps,
            phase: [0.0; 2],
            drift,
            drift_step: DRIFT_HZ.map(|hz| TAU * hz / rate),
            low_cut_a,
            wet_lp: [0.0; 2],
        }
    }

    fn run(&mut self, mono_in: f32, shape: Shape) -> [f32; 2] {
        self.pre.push(mono_in);
        let delayed = self.pre.get(shape.pre.min(self.pre.len - 1));
        self.bw = BANDWIDTH * delayed + (1.0 - BANDWIDTH) * self.bw;
        let mut x = self.bw;
        for d in &mut self.diffusers {
            x = d.run(x);
        }

        let prev = [self.d2[1].last(), self.d2[0].last()];
        for h in 0..2 {
            self.phase[h] = (self.phase[h] + self.drift_step[h]) % TAU;
            let swing = (self.phase[h].sin() + 1.0) * 0.5 * self.drift;
            let mut s = x + shape.decay * prev[h] + NOT_DENORMAL;
            s = self.ap1[h].run_drifting(s, swing);
            self.d1[h].push(s);
            let tap1 = self.d1[h].last();
            self.lp[h] = (1.0 - shape.damping) * tap1 + shape.damping * self.lp[h];
            let s = self.ap2[h].run(self.lp[h] * shape.decay);
            self.d2[h].push(s);
        }

        let mut wet = [0.0f32; 2];
        for (side, out) in wet.iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for &(h, st, off, sign) in &self.taps[side] {
                let sample = match st {
                    1 => self.d1[h].get(off.min(self.d1[h].len - 1)),
                    2 => self.ap2[h].line.get(off.min(self.ap2[h].line.len - 1)),
                    _ => self.d2[h].get(off.min(self.d2[h].len - 1)),
                };
                acc += sign * sample;
            }
            let raw = acc * shape.gain * 0.25;
            self.wet_lp[side] = self.low_cut_a * self.wet_lp[side] + (1.0 - self.low_cut_a) * raw;
            *out = raw - self.wet_lp[side];
        }
        wet
    }
}

pub struct Reverb {
    params: Arc<ReverbParams>,
    rate: f32,
    step: f32,
    seen: u32,
    target_mix: f32,
    mix: f32,
    room: RoomSize,
    shape: Shape,
    plate: Option<Plate>,
}

impl Reverb {
    pub fn new(params: Arc<ReverbParams>, rate: u32) -> Self {
        let rate = rate.max(1) as f32;
        let seen = params.0.load(Ordering::Relaxed);
        let (amount, room) = params.get();
        let target_mix = f32::from(amount) / 100.0;
        let plate = (target_mix > 0.0).then(|| Plate::new(rate));
        Self {
            params,
            rate,
            step: 1.0 / (rate * RAMP_MS / 1000.0).max(1.0),
            seen,
            target_mix,
            mix: target_mix,
            room,
            shape: room.shape(rate),
            plate,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.plate.is_none() && (self.params.0.load(Ordering::Relaxed) & 0x7f) == 0
    }

    pub fn process(&mut self, frame: &mut [f32]) -> bool {
        let bits = self.params.0.load(Ordering::Relaxed);
        if bits != self.seen {
            self.seen = bits;
            let (amount, room) = self.params.get();
            self.target_mix = f32::from(amount) / 100.0;
            if room != self.room {
                self.room = room;
                self.shape = room.shape(self.rate);
            }
            if self.target_mix > 0.0 && self.plate.is_none() {
                self.plate = Some(Plate::new(self.rate));
            }
        }
        let Some(plate) = self.plate.as_mut() else {
            return false;
        };
        if frame.len() < 2 {
            return false;
        }
        let diff = self.target_mix - self.mix;
        if diff.abs() <= self.step {
            self.mix = self.target_mix;
        } else {
            self.mix += diff.signum() * self.step;
        }
        let mono_in = 0.5 * (frame[0] + frame[1]);
        let wet = plate.run(mono_in, self.shape);
        let dry_gain = 1.0 - DRY_DIP * self.mix;
        let wet_gain = MAX_WET * self.mix;
        frame[0] = frame[0] * dry_gain + wet[0] * wet_gain;
        frame[1] = frame[1] * dry_gain + wet[1] * wet_gain;
        if self.target_mix == 0.0 && self.mix == 0.0 {
            self.plate = None;
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypasses_when_off_and_adds_tail_when_enabled() {
        let params = Arc::new(ReverbParams::default());
        let mut rev = Reverb::new(Arc::clone(&params), 48_000);
        let mut frame = [0.5, 0.5];
        assert!(!rev.process(&mut frame));
        assert_eq!(frame, [0.5, 0.5]);

        params.set(80, RoomSize::Hall);
        let mut energy = 0.0f32;
        for n in 0..8_000 {
            let mut f = if n == 0 { [1.0, 1.0] } else { [0.0, 0.0] };
            rev.process(&mut f);
            if n > 2_000 {
                energy += f[0] * f[0] + f[1] * f[1];
            }
        }
        assert!(energy > 0.005, "expected reverb tail energy, got {energy}");
    }
}
