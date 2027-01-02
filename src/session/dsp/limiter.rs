//! Real-time peak limiter with 2 ms lookahead, -1 dBFS ceiling, and ~100 ms release.
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/limiter.rs`: keeps normalization, EQ, bass boost,
//! and crossfeed/balance peaks from clipping without altering audio below the ceiling.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// -1 dBFS ceiling leaving headroom for device resampling.
pub const CEILING: f32 = 0.891;
pub const LOOKAHEAD_MS: u32 = 2;
const RELEASE_MS: f32 = 100.0;

pub struct Limiter {
    on: Arc<AtomicBool>,
    boost_until: u64,
    channels: usize,
    delay: Vec<f32>,
    at: usize,
    peaks: VecDeque<(u64, f32)>,
    frame: u64,
    lookahead: u64,
    peak: f32,
    idle: bool,
    gain: f32,
    attack: f32,
    release: f32,
}

impl Limiter {
    pub fn new(on: Arc<AtomicBool>, sample_rate: u32, channels: u16) -> Self {
        let channels = channels.max(1) as usize;
        let lookahead = (u64::from(sample_rate) * u64::from(LOOKAHEAD_MS) / 1000).max(2);
        let attack = 1.0 - (-6.0 / (lookahead - 1) as f32).exp();
        let release = 1.0 - (-1000.0 / (RELEASE_MS * sample_rate.max(1) as f32)).exp();
        Self {
            on,
            boost_until: 0,
            channels,
            delay: vec![0.0; lookahead as usize * channels],
            at: 0,
            peaks: VecDeque::new(),
            frame: 0,
            lookahead,
            peak: 0.0,
            idle: false,
            gain: 1.0,
            attack,
            release,
        }
    }

    /// Forces limiting active for the current frame until it leaves the lookahead buffer.
    pub fn boost(&mut self) {
        self.boost_until = self.frame + self.lookahead + 1;
    }

    pub fn is_active(&self) -> bool {
        self.frame < self.boost_until || self.on.load(Ordering::Relaxed)
    }

    /// Processes one interleaved sample, returning the delayed limited sample.
    /// The lookahead delay stays constant even when bypassed to prevent clicks.
    pub fn process(&mut self, s: f32, channel: usize) -> f32 {
        if channel == 0 && self.idle && self.is_active() {
            self.rebuild_peaks();
        }
        let out = std::mem::replace(&mut self.delay[self.at], s);
        self.at = (self.at + 1) % self.delay.len();
        if !self.idle {
            self.peak = self.peak.max(s.abs());
        }
        if channel + 1 >= self.channels {
            self.end_frame();
        }
        (out * self.gain).clamp(-1.0, 1.0)
    }

    fn end_frame(&mut self) {
        if self.idle {
            self.frame += 1;
            return;
        }
        let peak = std::mem::take(&mut self.peak);
        self.push_peak(self.frame, peak);
        while self
            .peaks
            .front()
            .is_some_and(|&(f, _)| f + self.lookahead <= self.frame)
        {
            self.peaks.pop_front();
        }
        self.frame += 1;
        let active = self.is_active();
        let loudest = self.peaks.front().map_or(0.0, |&(_, p)| p);
        let want = if active && loudest > CEILING {
            CEILING / loudest
        } else {
            1.0
        };
        let k = if want < self.gain {
            self.attack
        } else {
            self.release
        };
        let next = self.gain + (want - self.gain) * k;
        self.gain = if want == 1.0 && next == self.gain {
            1.0
        } else {
            next
        };
        if !active && self.gain == 1.0 {
            self.idle = true;
            self.peaks.clear();
        }
    }

    fn push_peak(&mut self, frame: u64, peak: f32) {
        while self.peaks.back().is_some_and(|&(_, p)| p <= peak) {
            self.peaks.pop_back();
        }
        self.peaks.push_back((frame, peak));
    }

    fn rebuild_peaks(&mut self) {
        self.idle = false;
        self.peaks.clear();
        let len = self.delay.len();
        for k in 0..self.lookahead {
            let Some(frame) = (self.frame + k).checked_sub(self.lookahead) else {
                continue;
            };
            let start = self.at + k as usize * self.channels;
            let peak = (0..self.channels)
                .map(|c| self.delay[(start + c) % len].abs())
                .fold(0.0, f32::max);
            self.push_peak(frame, peak);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(l: &mut Limiter, frames: usize, f: impl Fn(usize) -> f32) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| [f(i), f(i)])
            .enumerate()
            .map(|(n, s)| l.process(s, n % 2))
            .collect()
    }

    fn sine(i: usize, amp: f32) -> f32 {
        amp * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin()
    }

    #[test]
    fn below_ceiling_only_delays() {
        let mut l = Limiter::new(Arc::new(AtomicBool::new(true)), 48_000, 2);
        let out = run(&mut l, 2_400, |i| sine(i, 0.75));
        let lag = 96;
        for i in 0..2_400 - lag {
            assert_eq!(out[(i + lag) * 2], sine(i, 0.75));
        }
    }

    #[test]
    fn holds_peaks_under_ceiling_and_releases() {
        let mut l = Limiter::new(Arc::new(AtomicBool::new(true)), 48_000, 2);
        let out = run(&mut l, 24_000, |i| {
            if i < 12_000 {
                sine(i, 2.0)
            } else {
                sine(i, 0.4)
            }
        });
        let max_loud = out[..12_000 * 2].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(max_loud <= CEILING * 1.01, "peak {max_loud}");
        // After ~250ms of quiet audio it should have released.
        let tail_peak = out[23_000 * 2..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((tail_peak - 0.4).abs() < 0.02, "tail={tail_peak}");
    }

    #[test]
    fn toggling_keeps_constant_delay() {
        let on = Arc::new(AtomicBool::new(false));
        let mut l = Limiter::new(Arc::clone(&on), 48_000, 2);
        let mut out = run(&mut l, 1_000, |i| sine(i, 0.7));
        on.store(true, Ordering::Relaxed);
        out.extend(run(&mut l, 1_000, |i| sine(i + 1_000, 0.7)));
        on.store(false, Ordering::Relaxed);
        out.extend(run(&mut l, 1_000, |i| sine(i + 2_000, 0.7)));
        for i in 0..3_000 - 96 {
            assert_eq!(out[(i + 96) * 2], sine(i, 0.7));
        }
    }
}
