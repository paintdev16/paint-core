//! Real-time streaming speed (0.5x..=2.0x) and pitch transpose (±12 semitones).
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/tempo.rs`: applies streaming WSOLA overlap-add
//! time-stretching followed by linear resampling without buffering the entire track in
//! memory, while advancing `song_ms` in the recording's own timeline.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use rodio::{ChannelCount, SampleRate, Source};

pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 2.0;
pub const MAX_SEMITONES: i32 = 12;
const STRETCH_WINDOW_SECS: f64 = 0.02;
const STRETCH_SEARCH_SECS: f64 = 0.015;
const COARSE: usize = 4;

/// Lock-free speed/pitch control shared with a streaming `TempoSource`.
pub struct SpeedControl {
    speed_bits: AtomicU32,
    keep_pitch: AtomicBool,
    pitch_bits: AtomicU32,
    pitch_semitones: std::sync::atomic::AtomicI32,
}

impl Default for SpeedControl {
    fn default() -> Self {
        Self {
            speed_bits: AtomicU32::new(1f32.to_bits()),
            keep_pitch: AtomicBool::new(true),
            pitch_bits: AtomicU32::new(1f32.to_bits()),
            pitch_semitones: std::sync::atomic::AtomicI32::new(0),
        }
    }
}

pub fn pitch_ratio(semitones: i32) -> f32 {
    2f64.powf(f64::from(semitones.clamp(-MAX_SEMITONES, MAX_SEMITONES)) / 12.0) as f32
}

impl SpeedControl {
    pub fn set_speed(&self, speed: f32) {
        let speed = (speed.clamp(MIN_SPEED, MAX_SPEED) * 1000.0).round() / 1000.0;
        self.speed_bits.store(speed.to_bits(), Ordering::Relaxed);
    }

    pub fn speed(&self) -> f32 {
        f32::from_bits(self.speed_bits.load(Ordering::Relaxed))
    }

    pub fn set_keep_pitch(&self, keep: bool) {
        self.keep_pitch.store(keep, Ordering::Relaxed);
    }

    pub fn keeps_pitch(&self) -> bool {
        self.keep_pitch.load(Ordering::Relaxed)
    }

    pub fn set_pitch_semitones(&self, semitones: i32) {
        let clamped = semitones.clamp(-MAX_SEMITONES, MAX_SEMITONES);
        self.pitch_semitones.store(clamped, Ordering::Relaxed);
        self.pitch_bits
            .store(pitch_ratio(clamped).to_bits(), Ordering::Relaxed);
    }

    pub fn pitch_semitones(&self) -> i32 {
        self.pitch_semitones.load(Ordering::Relaxed)
    }

    pub fn pitch(&self) -> f32 {
        f32::from_bits(self.pitch_bits.load(Ordering::Relaxed))
    }

    /// Returns `(stretch_ratio, resample_ratio)` whose product equals `speed`.
    pub fn stages(&self) -> (f32, f32) {
        let speed = self.speed();
        let resample = if self.keeps_pitch() { 1.0 } else { speed } * self.pitch();
        let resample = resample.max(speed / MAX_SPEED);
        (speed / resample, resample)
    }
}

/// Streaming WSOLA + resampler wrapper tracking exact source position in `song_ms`.
pub struct TempoSource<S> {
    inner: S,
    control: Arc<SpeedControl>,
    channels: usize,
    rate: u32,
    song_ms: Arc<AtomicU64>,
    input_frames: u64,
    ended: bool,
    window: usize,
    hop: usize,
    search: usize,
    hann: Vec<f32>,
    in_buf: Vec<f32>,
    overlap: Vec<f32>,
    read_pos: f64,
    stretched: VecDeque<f32>,
    prev_frame: Vec<f32>,
    cur_frame: Vec<f32>,
    resamp_frac: f64,
    has_cur: bool,
    out_buf: VecDeque<f32>,
}

impl<S> TempoSource<S>
where
    S: Source + Iterator<Item = f32>,
{
    pub fn new(inner: S, control: Arc<SpeedControl>, song_ms: Arc<AtomicU64>) -> Self {
        let channels = usize::from(inner.channels().get().max(1));
        let rate = inner.sample_rate().get().max(1);
        let window = ((f64::from(rate) * STRETCH_WINDOW_SECS).round() as usize).max(16) & !1;
        let hop = window / 2;
        let search = ((f64::from(rate) * STRETCH_SEARCH_SECS).round() as usize).max(4);
        let hann: Vec<f32> = (0..window)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / window as f64).cos() as f32)
            .collect();
        Self {
            inner,
            control,
            channels,
            rate,
            song_ms,
            input_frames: 0,
            ended: false,
            window,
            hop,
            search,
            hann,
            in_buf: Vec::new(),
            overlap: vec![0.0; hop * channels],
            read_pos: 0.0,
            stretched: VecDeque::new(),
            prev_frame: vec![0.0; channels],
            cur_frame: vec![0.0; channels],
            resamp_frac: 0.0,
            has_cur: false,
            out_buf: VecDeque::new(),
        }
    }

    pub fn song_position(&self) -> Duration {
        Duration::from_millis(self.song_ms.load(Ordering::Relaxed))
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    fn pull_input_frames(&mut self, needed_frames: usize) {
        let ch = self.channels;
        while !self.ended && (self.in_buf.len() / ch) < needed_frames {
            for _ in 0..ch {
                match self.inner.next() {
                    Some(s) => self.in_buf.push(s),
                    None => {
                        self.ended = true;
                        break;
                    }
                }
            }
            if !self.ended {
                self.input_frames = self.input_frames.saturating_add(1);
                let ms = (self.input_frames as f64 * 1000.0 / f64::from(self.rate)) as u64;
                self.song_ms.store(ms, Ordering::Relaxed);
            }
        }
    }

    fn best_offset(&self, nominal: usize) -> usize {
        let ch = self.channels;
        let max_start = (self.in_buf.len() / ch).saturating_sub(self.window);
        let lo = nominal.saturating_sub(self.search);
        let hi = nominal.saturating_add(self.search).min(max_start);
        if lo >= hi {
            return nominal.min(max_start);
        }
        let mut best = nominal.clamp(lo, hi);
        let mut best_score = f32::NEG_INFINITY;
        for cand in (lo..=hi).step_by(COARSE) {
            let mut score = 0.0f32;
            for i in (0..self.hop).step_by(COARSE) {
                let a = self.overlap[i * ch];
                let b = self.in_buf[(cand + i) * ch];
                score += a * b;
            }
            if score > best_score {
                best_score = score;
                best = cand;
            }
        }
        let fine_lo = best.saturating_sub(COARSE).max(lo);
        let fine_hi = best.saturating_add(COARSE).min(hi);
        for cand in fine_lo..=fine_hi {
            let mut score = 0.0f32;
            for i in (0..self.hop).step_by(2) {
                score += self.overlap[i * ch] * self.in_buf[(cand + i) * ch];
            }
            if score > best_score {
                best_score = score;
                best = cand;
            }
        }
        best
    }

    fn produce_stretched(&mut self, stretch: f32) -> bool {
        let ch = self.channels;
        let nominal = self.read_pos.round() as usize;
        let need = nominal + self.search + self.window;
        self.pull_input_frames(need);
        if self.in_buf.len() / ch < self.window {
            if self.ended && !self.in_buf.is_empty() {
                self.stretched.extend(self.in_buf.drain(..));
                return !self.stretched.is_empty();
            }
            return false;
        }
        let chosen = self.best_offset(nominal);
        for i in 0..self.hop {
            let w_in = self.hann[i];
            for c in 0..ch {
                let s = self.overlap[i * ch + c] + self.in_buf[(chosen + i) * ch + c] * w_in;
                self.stretched.push_back(s);
            }
        }
        for i in 0..self.hop {
            let w_out = self.hann[self.hop + i];
            for c in 0..ch {
                self.overlap[i * ch + c] = self.in_buf[(chosen + self.hop + i) * ch + c] * w_out;
            }
        }
        self.read_pos += self.hop as f64 * f64::from(stretch);
        let drop_frames = (self.read_pos as usize).saturating_sub(self.search);
        if drop_frames > 0 && drop_frames * ch <= self.in_buf.len() {
            self.in_buf.drain(..drop_frames * ch);
            self.read_pos -= drop_frames as f64;
        }
        true
    }

    fn next_stretched_frame(&mut self, stretch: f32) -> Option<[f32; 2]> {
        let ch = self.channels;
        while self.stretched.len() < ch {
            if !self.produce_stretched(stretch) {
                return None;
            }
        }
        let first = self.stretched.pop_front()?;
        let second = if ch >= 2 {
            let s = self.stretched.pop_front()?;
            for _ in 2..ch {
                let _ = self.stretched.pop_front();
            }
            s
        } else {
            first
        };
        Some([first, second])
    }

    fn refill(&mut self) {
        let (stretch, resample) = self.control.stages();
        // Fast exact bypass at 1.0x speed, 0 semitones.
        if (stretch - 1.0).abs() < 1e-4
            && (resample - 1.0).abs() < 1e-4
            && self.stretched.is_empty()
        {
            self.pull_input_frames(1);
            let drain = self.channels.min(self.in_buf.len());
            for _ in 0..drain {
                self.out_buf.push_back(self.in_buf.remove(0));
            }
            return;
        }
        if !self.has_cur {
            if let Some(f) = self.next_stretched_frame(stretch) {
                self.prev_frame = self.cur_frame.clone();
                self.cur_frame[0] = f[0];
                if self.channels >= 2 {
                    self.cur_frame[1] = f[1];
                }
                self.has_cur = true;
            } else {
                return;
            }
        }
        let t = self.resamp_frac as f32;
        for c in 0..self.channels {
            let a = self.prev_frame[c];
            let b = self.cur_frame[c];
            self.out_buf.push_back(a + (b - a) * t);
        }
        self.resamp_frac += f64::from(resample);
        while self.resamp_frac >= 1.0 {
            self.resamp_frac -= 1.0;
            self.prev_frame.copy_from_slice(&self.cur_frame);
            if let Some(f) = self.next_stretched_frame(stretch) {
                self.cur_frame[0] = f[0];
                if self.channels >= 2 {
                    self.cur_frame[1] = f[1];
                }
            } else {
                self.has_cur = false;
                break;
            }
        }
    }
}

impl<S> Iterator for TempoSource<S>
where
    S: Source + Iterator<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.out_buf.is_empty() {
            self.refill();
        }
        self.out_buf.pop_front()
    }
}

impl<S> Source for TempoSource<S>
where
    S: Source + Iterator<Item = f32>,
{
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    fn make_tone(rate: u32, secs: f32) -> SamplesBuffer {
        let frames = (rate as f32 * secs) as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (i as f32 * std::f32::consts::TAU * 440.0 / rate as f32).sin() * 0.4;
            samples.push(s);
            samples.push(s);
        }
        SamplesBuffer::new(
            NonZero::new(2).unwrap(),
            NonZero::new(rate).unwrap(),
            samples,
        )
    }

    #[test]
    fn bypasses_at_unity_speed_and_zero_pitch() {
        let ctrl = Arc::new(SpeedControl::default());
        assert_eq!(ctrl.stages(), (1.0, 1.0));
        let song_ms = Arc::new(AtomicU64::new(0));
        let src = make_tone(48_000, 0.25);
        let expected: Vec<f32> = make_tone(48_000, 0.25).collect();
        let actual: Vec<f32> = TempoSource::new(src, ctrl, Arc::clone(&song_ms)).collect();
        assert_eq!(actual, expected);
        assert!(song_ms.load(Ordering::Relaxed) >= 245);
    }

    #[test]
    fn double_speed_halves_output_length_and_tracks_song_clock() {
        let ctrl = Arc::new(SpeedControl::default());
        ctrl.set_speed(2.0);
        ctrl.set_keep_pitch(true);
        let song_ms = Arc::new(AtomicU64::new(0));
        let out: Vec<f32> =
            TempoSource::new(make_tone(48_000, 1.0), ctrl, Arc::clone(&song_ms)).collect();
        let out_secs = out.len() as f32 / (2.0 * 48_000.0);
        assert!((out_secs - 0.5).abs() < 0.08, "out_secs={out_secs}");
        assert!(song_ms.load(Ordering::Relaxed) >= 950);
    }

    #[test]
    fn pitch_transpose_changes_stages_without_breaking_output() {
        let ctrl = Arc::new(SpeedControl::default());
        ctrl.set_pitch_semitones(2);
        let (stretch, resample) = ctrl.stages();
        assert!((stretch * resample - 1.0).abs() < 0.001);
        assert!(resample > 1.1 && stretch < 0.9);
    }
}
