use ebur128::{EbuR128, Mode};
use rodio::{Source, buffer::SamplesBuffer};

use super::LocalPlaybackError;

const TARGET_LUFS: f64 = -14.0;
const MAX_BOOST_DB: f64 = 12.0;
const SAMPLE_PEAK_CEILING_DBFS: f64 = -1.0;

#[derive(Clone, Copy)]
pub(super) struct Loudness {
    pub lufs: Option<f64>,
    pub gain: f32,
}

pub(super) fn measure(mut source: SamplesBuffer) -> Result<Loudness, LocalPlaybackError> {
    let channels = u32::from(source.channels().get());
    let rate = source.sample_rate().get();
    if channels > 2 || !(8_000..=192_000).contains(&rate) {
        return Err(LocalPlaybackError::LoudnessFormat);
    }
    if !source.len().is_multiple_of(channels as usize) {
        return Err(LocalPlaybackError::InvalidLoudnessSamples);
    }
    let mut meter = EbuR128::new(
        channels,
        rate,
        Mode::I | Mode::SAMPLE_PEAK | Mode::HISTOGRAM,
    )?;
    let block_samples = (rate / 10 * channels) as usize;
    let mut block = Vec::with_capacity(block_samples);
    while source.len() > 0 {
        block.clear();
        block.extend(source.by_ref().take(block_samples));
        if block.iter().any(|sample| !sample.is_finite()) {
            return Err(LocalPlaybackError::InvalidLoudnessSamples);
        }
        meter.add_frames_f32(&block)?;
    }

    let lufs = meter.loudness_global()?;
    let lufs = lufs.is_finite().then_some(lufs);
    let desired_db = lufs.map_or(0.0, |lufs| (TARGET_LUFS - lufs).min(MAX_BOOST_DB));
    let mut peak = 0.0_f64;
    for channel in 0..channels {
        peak = peak.max(meter.sample_peak(channel)?);
    }
    let desired_gain = 10_f64.powf(desired_db / 20.0);
    let ceiling = 10_f64.powf(SAMPLE_PEAK_CEILING_DBFS / 20.0);
    let gain = if peak > 0.0 {
        desired_gain.min(ceiling / peak)
    } else {
        desired_gain
    };
    Ok(Loudness {
        lufs,
        gain: gain as f32,
    })
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use super::*;

    #[test]
    fn normalizes_tones_with_different_levels_toward_the_same_loudness() {
        let channels = NonZeroU16::MIN;
        let rate = NonZeroU32::new(8_000).unwrap();
        let analyze = |amplitude| {
            let samples = (0..8_000)
                .map(|frame| {
                    amplitude * (frame as f32 * std::f32::consts::TAU * 440.0 / 8_000.0).sin()
                })
                .collect::<Vec<_>>();
            measure(SamplesBuffer::new(channels, rate, samples)).unwrap()
        };
        let quiet = analyze(0.10);
        let loud = analyze(0.65);
        assert!(quiet.gain > 1.0 && loud.gain < 1.0);
        for analyzed in [quiet, loud] {
            let adjusted_lufs = analyzed.lufs.unwrap() + 20.0 * f64::from(analyzed.gain).log10();
            assert!((adjusted_lufs - TARGET_LUFS).abs() < 0.1);
        }
        assert!((quiet.gain * 0.10 - loud.gain * 0.65).abs() < 0.015);
    }

    #[test]
    fn peak_ceiling_attenuates_short_audio_and_silence_keeps_unity_gain() {
        let channels = NonZeroU16::MIN;
        let rate = NonZeroU32::new(8_000).unwrap();
        let mut samples = vec![0.0; 800];
        let silent = measure(SamplesBuffer::new(channels, rate, samples.clone())).unwrap();
        assert_eq!(silent.lufs, None);
        assert_eq!(silent.gain, 1.0);

        samples[50] = 1.0;
        let transient = measure(SamplesBuffer::new(channels, rate, samples)).unwrap();
        assert_eq!(transient.lufs, None);
        assert!((transient.gain - 0.891_251).abs() < 1e-6);
    }
}
