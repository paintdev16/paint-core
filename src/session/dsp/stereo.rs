//! BS2B headphone crossfeed, mono downmix, and constant-power stereo balance.
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/stereo.rs`.

use std::f32::consts::{FRAC_PI_4, SQRT_2};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const RAMP_MS: f32 = 20.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Crossfeed {
    #[default]
    Off,
    Light,
    Medium,
    Strong,
}

impl Crossfeed {
    pub const ALL: [Self; 4] = [Self::Off, Self::Light, Self::Medium, Self::Strong];

    fn filter(self) -> Option<(f64, f64)> {
        match self {
            Self::Off => None,
            Self::Light => Some((650.0, 9.5)),
            Self::Medium => Some((700.0, 6.0)),
            Self::Strong => Some((700.0, 4.5)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StereoSettings {
    pub crossfeed: Crossfeed,
    pub mono: bool,
    /// -100 (left) to +100 (right).
    pub balance: i8,
}

impl StereoSettings {
    fn to_bits(self) -> u32 {
        (self.crossfeed as u32)
            | (u32::from(self.mono) << 8)
            | (u32::from(self.balance.clamp(-100, 100) as u8) << 16)
    }

    fn from_bits(bits: u32) -> Self {
        let crossfeed = Crossfeed::ALL
            .get((bits & 0xff) as usize)
            .copied()
            .unwrap_or_default();
        Self {
            crossfeed,
            mono: ((bits >> 8) & 1) == 1,
            balance: ((bits >> 16) as u8) as i8,
        }
    }
}

#[derive(Default)]
pub struct StereoParams(AtomicU32);

impl StereoParams {
    pub fn set(&self, settings: StereoSettings) {
        self.0.store(settings.to_bits(), Ordering::Relaxed);
    }

    pub fn get(&self) -> StereoSettings {
        StereoSettings::from_bits(self.0.load(Ordering::Relaxed))
    }
}

fn balance_gains(pan: f32) -> [f32; 2] {
    if pan == 0.0 {
        return [1.0, 1.0];
    }
    let t = (pan.clamp(-1.0, 1.0) + 1.0) * FRAC_PI_4;
    [(SQRT_2 * t.cos()).max(0.0), SQRT_2 * t.sin()]
}

#[derive(Clone, Copy)]
struct Coefs {
    a0_lo: f64,
    b1_lo: f64,
    a0_hi: f64,
    a1_hi: f64,
    b1_hi: f64,
    gain: f64,
}

impl Coefs {
    fn new((cut, feed_db): (f64, f64), rate: f64) -> Self {
        let lo_db = feed_db * -5.0 / 6.0 - 3.0;
        let hi_db = feed_db / 6.0 - 3.0;
        let g_lo = 10f64.powf(lo_db / 20.0);
        let g_hi = 1.0 - 10f64.powf(hi_db / 20.0);
        let cut_hi = cut * 2f64.powf((lo_db - 20.0 * g_hi.log10()) / 12.0);
        let (x_lo, x_hi) = (
            (-2.0 * PI * cut / rate).exp(),
            (-2.0 * PI * cut_hi / rate).exp(),
        );
        Self {
            a0_lo: g_lo * (1.0 - x_lo),
            b1_lo: x_lo,
            a0_hi: 1.0 - g_hi * (1.0 - x_hi),
            a1_hi: -x_hi,
            b1_hi: x_hi,
            gain: 1.0 / (1.0 - g_hi + g_lo),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Delays {
    lo: [f64; 2],
    hi: [f64; 2],
    last: [f64; 2],
}

pub struct Stereo {
    params: Arc<StereoParams>,
    rate: f64,
    step: f32,
    bits: u32,
    want: StereoSettings,
    crossfeed: Crossfeed,
    coefs: Option<Coefs>,
    delays: Delays,
    mix: f32,
    mono: f32,
    pan: f32,
    gains: [f32; 2],
    idle: bool,
}

impl Stereo {
    pub fn new(params: Arc<StereoParams>, rate: u32) -> Self {
        let rate = f64::from(rate.max(1));
        let mut s = Self {
            params,
            rate,
            step: 1.0 / (rate as f32 * RAMP_MS / 1000.0).max(1.0),
            bits: 0,
            want: StereoSettings::default(),
            crossfeed: Crossfeed::Off,
            coefs: None,
            delays: Delays::default(),
            mix: 0.0,
            mono: 0.0,
            pan: 0.0,
            gains: [1.0; 2],
            idle: true,
        };
        s.read();
        s.set_crossfeed();
        (s.mix, s.mono, s.pan) = s.targets();
        s.gains = balance_gains(s.pan);
        s.idle = s.mix == 0.0 && s.mono == 0.0 && s.pan == 0.0;
        s
    }

    fn read(&mut self) {
        let bits = self.params.0.load(Ordering::Relaxed);
        if bits != self.bits {
            self.bits = bits;
            self.want = StereoSettings::from_bits(bits);
            self.idle = false;
        }
    }

    fn set_crossfeed(&mut self) {
        self.crossfeed = self.want.crossfeed;
        self.coefs = self.crossfeed.filter().map(|f| Coefs::new(f, self.rate));
        self.delays = Delays::default();
    }

    fn targets(&self) -> (f32, f32, f32) {
        (
            if self.want.crossfeed == Crossfeed::Off {
                0.0
            } else {
                1.0
            },
            if self.want.mono { 1.0 } else { 0.0 },
            f32::from(self.want.balance) / 100.0,
        )
    }

    fn approach(cur: &mut f32, target: f32, step: f32) {
        let d = target - *cur;
        if d.abs() <= step {
            *cur = target;
        } else {
            *cur += d.signum() * step;
        }
    }

    pub fn is_idle(&self) -> bool {
        self.idle && self.params.0.load(Ordering::Relaxed) == self.bits
    }

    /// Processes a stereo frame in place. Returns `true` if balance boosted peaks above unity
    /// (signaling the global limiter to protect output).
    pub fn process(&mut self, frame: &mut [f32]) -> bool {
        self.read();
        if self.idle || frame.len() < 2 {
            return false;
        }
        let (t_mix, t_mono, t_pan) = self.targets();
        if self.want.crossfeed != self.crossfeed && self.mix == 0.0 {
            self.set_crossfeed();
        }
        let want_mix = if self.want.crossfeed == self.crossfeed {
            t_mix
        } else {
            0.0
        };
        Self::approach(&mut self.mix, want_mix, self.step);
        Self::approach(&mut self.mono, t_mono, self.step);
        let old_pan = self.pan;
        Self::approach(&mut self.pan, t_pan, self.step);
        if self.pan != old_pan {
            self.gains = balance_gains(self.pan);
        }

        let (mut l, mut r) = (f64::from(frame[0]), f64::from(frame[1]));
        if let Some(c) = self.coefs
            && self.mix > 0.0
        {
            let mut out = [0.0f64; 2];
            for ch in 0..2 {
                let own = if ch == 0 { l } else { r };
                let other = if ch == 0 { r } else { l };
                let lo = c.a0_lo * other + c.b1_lo * self.delays.lo[ch];
                let hi =
                    c.a0_hi * own + c.a1_hi * self.delays.last[ch] + c.b1_hi * self.delays.hi[ch];
                self.delays.lo[ch] = if lo.abs() < 1e-20 { 0.0 } else { lo };
                self.delays.hi[ch] = if hi.abs() < 1e-20 { 0.0 } else { hi };
                self.delays.last[ch] = own;
                out[ch] = (lo + hi) * c.gain;
            }
            let m = f64::from(self.mix);
            l += (out[0] - l) * m;
            r += (out[1] - r) * m;
        }
        if self.mono > 0.0 {
            let mid = 0.5 * (l + r);
            let m = f64::from(self.mono);
            l += (mid - l) * m;
            r += (mid - r) * m;
        }
        frame[0] = l as f32 * self.gains[0];
        frame[1] = r as f32 * self.gains[1];
        if self.mix == t_mix
            && self.mono == t_mono
            && self.pan == t_pan
            && self.mix == 0.0
            && self.mono == 0.0
            && self.pan == 0.0
        {
            self.idle = true;
            self.delays = Delays::default();
        }
        self.gains[0] > 1.001 || self.gains[1] > 1.001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_bypasses_and_mono_sums_channels() {
        let params = Arc::new(StereoParams::default());
        let mut s = Stereo::new(Arc::clone(&params), 48_000);
        let mut frame = [0.8, -0.2];
        assert!(!s.process(&mut frame));
        assert_eq!(frame, [0.8, -0.2]);

        params.set(StereoSettings {
            crossfeed: Crossfeed::Off,
            mono: true,
            balance: 0,
        });
        for _ in 0..2_000 {
            frame = [0.8, -0.2];
            s.process(&mut frame);
        }
        assert!((frame[0] - 0.3).abs() < 0.001);
        assert!((frame[1] - 0.3).abs() < 0.001);
    }

    #[test]
    fn balance_hard_left_silences_right_and_signals_boost() {
        let params = Arc::new(StereoParams::default());
        params.set(StereoSettings {
            crossfeed: Crossfeed::Off,
            mono: false,
            balance: -100,
        });
        let mut s = Stereo::new(params, 48_000);
        let mut frame = [0.5, 0.5];
        let boosted = s.process(&mut frame);
        assert!(boosted);
        assert!(frame[1].abs() < 1e-4);
        assert!((frame[0] - 0.5 * SQRT_2).abs() < 1e-3);
    }
}
