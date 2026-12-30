//! Rolling energy for the Android player header. No audio buffers leave the mixer.

use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Waveform {
    window_samples: u32,
    count: u32,
    energy: f32,
    history: u64,
}

impl Waveform {
    pub(super) fn new(rate: u64, channels: u64) -> Self {
        Self {
            window_samples: ((rate / 25).max(1) * channels) as u32,
            count: 0,
            energy: 0.0,
            history: 0,
        }
    }

    #[inline]
    pub(super) fn push(&mut self, sample: f32, output: &AtomicU64) {
        self.energy += sample * sample;
        self.count += 1;
        if self.count == self.window_samples {
            // Five 40 ms RMS windows. Newest level in the low byte.
            let rms = (self.energy / self.count as f32).sqrt();
            let level = (rms * 3.0).clamp(0.0, 1.0);
            self.history = ((self.history << 8) | (level * 255.0).round() as u64) & 0xff_ffff_ffff;
            output.store(self.history, Ordering::Relaxed);
            self.energy = 0.0;
            self.count = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_complete_stereo_windows_and_expires_old_energy() {
        let output = AtomicU64::default();
        let mut meter = Waveform::new(48_000, 2);
        for _ in 0..3839 {
            meter.push(-0.1, &output);
        }
        assert_eq!(output.load(Ordering::Relaxed), 0);
        meter.push(0.1, &output);
        let first = output.load(Ordering::Relaxed);
        assert!((76..=77).contains(&first));
        for _ in 0..3840 {
            meter.push(1.0, &output);
        }
        assert_eq!(output.load(Ordering::Relaxed), (first << 8) | 255);
        for _ in 0..(3840 * 5) {
            meter.push(0.0, &output);
        }
        assert_eq!(output.load(Ordering::Relaxed), 0);
    }
}
