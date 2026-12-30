use std::f64::consts::{SQRT_2, TAU};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};

use super::LocalPlaybackError;

/// Bass, midrange and treble gains in dB. Zero leaves a band flat.
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EqualizerSettings {
    pub bass_db: f32,
    pub mid_db: f32,
    pub treble_db: f32,
}

impl EqualizerSettings {
    fn gains(self) -> [f32; 3] {
        [self.bass_db, self.mid_db, self.treble_db]
    }

    pub(super) fn validate(self) -> Result<(), LocalPlaybackError> {
        if self
            .gains()
            .into_iter()
            .all(|gain| (-12.0..=12.0).contains(&gain))
        {
            Ok(())
        } else {
            Err(LocalPlaybackError::InvalidEqualizerGain)
        }
    }
}

/// ISO octave center frequencies (Hz) for the 10-band graphic equalizer.
pub const EQUALIZER_10_FREQUENCIES: [f64; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

/// Ten-band graphic equalizer gains in dB (−12.0 to +12.0). Zero leaves a band flat.
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Equalizer10Settings {
    pub bands_db: [f32; 10],
}

impl Equalizer10Settings {
    pub fn from_bands(bands_db: [f32; 10]) -> Self {
        Self { bands_db }
    }

    pub(crate) fn validate(self) -> Result<(), LocalPlaybackError> {
        if self
            .bands_db
            .into_iter()
            .all(|gain| (-12.0..=12.0).contains(&gain))
        {
            Ok(())
        } else {
            Err(LocalPlaybackError::InvalidEqualizerGain)
        }
    }

    pub(crate) fn to_bits(self) -> [u32; 10] {
        self.bands_db.map(f32::to_bits)
    }

    pub(crate) fn from_bits(bits: [u32; 10]) -> Self {
        Self {
            bands_db: bits.map(f32::from_bits),
        }
    }
}

/// Built-in presets for the 10-band equalizer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum EqualizerPreset {
    #[default]
    Flat,
    BassBoost,
    TrebleBoost,
    Vocal,
    Rock,
    Pop,
    Jazz,
    Classical,
    Electronic,
    Acoustic,
    Custom,
}

impl EqualizerPreset {
    /// Returns the default 10-band curve for this preset.
    pub fn settings(self) -> Equalizer10Settings {
        let bands_db = match self {
            Self::Flat | Self::Custom => [0.0; 10],
            Self::BassBoost => [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            Self::TrebleBoost => [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.5, 4.0, 5.0, 6.0],
            Self::Vocal => [-2.0, -2.0, -1.0, 1.5, 3.5, 4.0, 3.0, 1.0, -1.0, -2.0],
            Self::Rock => [4.5, 3.5, 2.0, 0.5, -1.0, -0.5, 1.5, 3.5, 4.5, 4.5],
            Self::Pop => [-1.0, 1.5, 3.0, 3.5, 1.5, -0.5, -1.0, 1.0, 2.5, 3.0],
            Self::Jazz => [3.0, 2.5, 1.5, 2.0, -1.5, -1.5, 0.0, 1.5, 3.0, 3.5],
            Self::Classical => [3.5, 3.0, 2.0, 1.0, -1.0, -1.0, 0.0, 2.0, 3.0, 3.5],
            Self::Electronic => [5.0, 4.5, 2.0, 0.0, -2.0, 0.5, 1.5, 3.5, 4.5, 5.0],
            Self::Acoustic => [3.0, 2.5, 1.0, 0.5, 1.5, 2.0, 2.5, 2.0, 1.5, 1.0],
        };
        Equalizer10Settings { bands_db }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum EqMode {
    ThreeBand(EqualizerSettings),
    TenBand(Equalizer10Settings, EqualizerPreset),
}

impl Default for EqMode {
    fn default() -> Self {
        Self::ThreeBand(EqualizerSettings::default())
    }
}

#[derive(Clone, Default)]
pub(super) struct Control(Arc<Mutex<EqMode>>);

impl Control {
    pub(super) fn settings(&self) -> EqualizerSettings {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            EqMode::ThreeBand(settings) => settings,
            EqMode::TenBand(settings, _) => EqualizerSettings {
                bass_db: settings.bands_db[2],
                mid_db: settings.bands_db[5],
                treble_db: settings.bands_db[8],
            },
        }
    }

    pub(super) fn settings_10(&self) -> Equalizer10Settings {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            EqMode::TenBand(settings, _) => settings,
            EqMode::ThreeBand(settings) => Equalizer10Settings {
                bands_db: [
                    settings.bass_db,
                    settings.bass_db,
                    settings.bass_db,
                    settings.bass_db * 0.5 + settings.mid_db * 0.5,
                    settings.mid_db,
                    settings.mid_db,
                    settings.mid_db * 0.5 + settings.treble_db * 0.5,
                    settings.treble_db,
                    settings.treble_db,
                    settings.treble_db,
                ],
            },
        }
    }

    pub(super) fn preset(&self) -> EqualizerPreset {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            EqMode::ThreeBand(s) if s == EqualizerSettings::default() => EqualizerPreset::Flat,
            EqMode::ThreeBand(_) => EqualizerPreset::Custom,
            EqMode::TenBand(_, preset) => preset,
        }
    }

    pub(super) fn set(&self, settings: EqualizerSettings) -> Result<(), LocalPlaybackError> {
        settings.validate()?;
        self.replace(settings);
        Ok(())
    }

    pub(super) fn set_10(
        &self,
        settings: Equalizer10Settings,
        preset: EqualizerPreset,
    ) -> Result<(), LocalPlaybackError> {
        settings.validate()?;
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = EqMode::TenBand(settings, preset);
        Ok(())
    }

    pub(super) fn replace(&self, settings: EqualizerSettings) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = EqMode::ThreeBand(settings);
    }
}

#[derive(Clone, Copy)]
enum Band {
    Bass,
    Mid,
    Treble,
}

#[derive(Clone, Copy)]
struct Coefficients {
    b: [f64; 3],
    a: [f64; 2],
}

impl Coefficients {
    fn for_band(band: Band, gain: f32, rate: SampleRate) -> Option<Self> {
        if gain == 0.0 {
            return None;
        }
        let (frequency, max_fraction) = match band {
            Band::Bass => (120.0_f64, 0.04),
            Band::Mid => (1_000.0, 0.18),
            Band::Treble => (4_000.0, 0.40),
        };
        let rate = f64::from(rate.get());
        let omega = TAU * frequency.min(rate * max_fraction) / rate;
        let (sin, cos) = omega.sin_cos();
        let gain = 10_f64.powf(f64::from(gain) / 40.0);
        let plus = gain + 1.0;
        let minus = gain - 1.0;
        let slope = SQRT_2 * gain.sqrt() * sin;
        // Robert Bristow-Johnson's Audio EQ Cookbook, with shelf slope S = 1 and mid Q = 1.
        let (b, [a0, a1, a2]) = match band {
            Band::Bass => (
                [
                    gain * (plus - minus * cos + slope),
                    2.0 * gain * (minus - plus * cos),
                    gain * (plus - minus * cos - slope),
                ],
                [
                    plus + minus * cos + slope,
                    -2.0 * (minus + plus * cos),
                    plus + minus * cos - slope,
                ],
            ),
            Band::Mid => (
                [1.0 + 0.5 * sin * gain, -2.0 * cos, 1.0 - 0.5 * sin * gain],
                [1.0 + 0.5 * sin / gain, -2.0 * cos, 1.0 - 0.5 * sin / gain],
            ),
            Band::Treble => (
                [
                    gain * (plus + minus * cos + slope),
                    -2.0 * gain * (minus + plus * cos),
                    gain * (plus + minus * cos - slope),
                ],
                [
                    plus - minus * cos + slope,
                    2.0 * (minus - plus * cos),
                    plus - minus * cos - slope,
                ],
            ),
        };
        Some(Self {
            b: b.map(|value| value / a0),
            a: [a1 / a0, a2 / a0],
        })
    }

    fn peaking(frequency: f64, gain: f32, q: f64, rate: SampleRate) -> Option<Self> {
        if gain == 0.0 {
            return None;
        }
        let rate = f64::from(rate.get());
        if frequency >= rate * 0.45 {
            return None;
        }
        let omega = TAU * frequency / rate;
        let (sin, cos) = omega.sin_cos();
        let a_gain = 10_f64.powf(f64::from(gain) / 40.0);
        let alpha = sin / (2.0 * q);
        let b = [1.0 + alpha * a_gain, -2.0 * cos, 1.0 - alpha * a_gain];
        let [a0, a1, a2] = [1.0 + alpha / a_gain, -2.0 * cos, 1.0 - alpha / a_gain];
        Some(Self {
            b: b.map(|value| value / a0),
            a: [a1 / a0, a2 / a0],
        })
    }
}

#[derive(Default, Clone, Copy)]
struct FilterState {
    first: f64,
    second: f64,
}

impl FilterState {
    fn apply(&mut self, coefficients: Coefficients, sample: f64) -> f64 {
        let output = coefficients.b[0] * sample + self.first;
        self.first = coefficients.b[1] * sample - coefficients.a[0] * output + self.second;
        self.second = coefficients.b[2] * sample - coefficients.a[1] * output;
        output
    }
}

pub(super) struct Equalized<S> {
    source: S,
    control: Control,
    mode: EqMode,
    filters: [Option<Coefficients>; 10],
    states: Vec<[FilterState; 10]>,
    channel: usize,
    headroom: f64,
    until_refresh: usize,
}

impl<S: Source> Equalized<S> {
    pub(super) fn new(source: S, control: &Control) -> Self {
        let channels = usize::from(source.channels().get());
        let mode = *control.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut equalizer = Self {
            source,
            control: control.clone(),
            mode: EqMode::default(),
            filters: [None; 10],
            states: vec![[FilterState::default(); 10]; channels],
            channel: 0,
            headroom: 1.0,
            until_refresh: 0,
        };
        equalizer.configure(mode);
        equalizer
    }

    fn configure(&mut self, mode: EqMode) {
        let rate = self.source.sample_rate();
        self.filters = [None; 10];
        let total_boost: f64 = match mode {
            EqMode::ThreeBand(settings) => {
                let gains = settings.gains();
                let bands = [Band::Bass, Band::Mid, Band::Treble];
                for index in 0..3 {
                    self.filters[index] = Coefficients::for_band(bands[index], gains[index], rate);
                }
                gains.into_iter().map(|gain| f64::from(gain.max(0.0))).sum()
            }
            EqMode::TenBand(settings, _) => {
                for (index, (&freq, &gain)) in EQUALIZER_10_FREQUENCIES
                    .iter()
                    .zip(settings.bands_db.iter())
                    .enumerate()
                {
                    self.filters[index] = Coefficients::peaking(freq, gain, 1.4, rate);
                }
                let max_boost = settings
                    .bands_db
                    .into_iter()
                    .fold(0.0_f32, |acc, g| acc.max(g.max(0.0)));
                f64::from(max_boost)
            }
        };
        self.states.fill([FilterState::default(); 10]);
        self.headroom = 10_f64.powf(-total_boost / 20.0);
        self.mode = mode;
    }

    fn is_flat(&self) -> bool {
        match self.mode {
            EqMode::ThreeBand(settings) => settings == EqualizerSettings::default(),
            EqMode::TenBand(settings, _) => settings == Equalizer10Settings::default(),
        }
    }
}

impl<S: Source> Iterator for Equalized<S> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.source.next()?;
        if self.until_refresh == 0 {
            // Control updates never block the output thread.
            let pending = self.control.0.try_lock().ok().map(|mode| *mode);
            if let Some(mode) = pending
                && mode != self.mode
            {
                self.configure(mode);
            }
            self.until_refresh = 64 * self.states.len();
        }
        self.until_refresh -= 1;
        if self.is_flat() {
            return Some(sample);
        }
        let channel = self.channel;
        self.channel = (channel + 1) % self.states.len();
        if !sample.is_finite() {
            return Some(0.0);
        }
        let mut value = f64::from(sample) * self.headroom;
        for (state, filter) in self.states[channel].iter_mut().zip(self.filters) {
            if let Some(filter) = filter {
                value = state.apply(filter, value);
            }
        }
        Some(value as f32)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.source.size_hint()
    }
}

impl<S: Source> Source for Equalized<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.source.try_seek(position)?;
        self.channel = 0;
        self.until_refresh = 0;
        self.states.fill([FilterState::default(); 10]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use rodio::buffer::SamplesBuffer;

    use super::*;

    fn sine(frequency: f64, stereo: bool) -> SamplesBuffer {
        let rate = NonZeroU32::new(48_000).unwrap();
        let channels = NonZeroU16::new(if stereo { 2 } else { 1 }).unwrap();
        let samples = (0..4_800)
            .flat_map(|frame| {
                let value =
                    (TAU * frequency * f64::from(frame) / f64::from(rate.get())).sin() as f32;
                [value, 0.0].into_iter().take(usize::from(channels.get()))
            })
            .collect::<Vec<_>>();
        SamplesBuffer::new(channels, rate, samples)
    }

    fn rms(samples: impl Iterator<Item = f32>, count: usize) -> f32 {
        (samples
            .take(count)
            .map(|sample| sample * sample)
            .sum::<f32>()
            / count as f32)
            .sqrt()
    }

    #[test]
    fn shelves_favor_their_bands_with_headroom_for_boosts() {
        let control = Control::default();
        let measured = |frequency| {
            rms(
                Equalized::new(sine(frequency, false), &control).skip(2_400),
                2_400,
            )
        };
        let flat_bass = measured(40.0);
        let flat_treble = measured(10_000.0);

        control
            .set(EqualizerSettings {
                bass_db: 6.0,
                ..EqualizerSettings::default()
            })
            .unwrap();
        assert!(measured(40.0) / flat_bass > 0.9);
        assert!(measured(10_000.0) / flat_treble < 0.55);

        control
            .set(EqualizerSettings {
                treble_db: 6.0,
                ..EqualizerSettings::default()
            })
            .unwrap();
        assert!(measured(40.0) / flat_bass < 0.55);
        assert!(measured(10_000.0) / flat_treble > 0.9);
    }

    #[test]
    fn live_midrange_cut_preserves_channel_isolation() {
        let control = Control::default();
        let mut output = Equalized::new(sine(1_000.0, true), &control);
        let flat = rms(output.by_ref().step_by(2), 960);
        // Advance past the right channel left by step_by so the next read starts on the left.
        assert_eq!(output.next(), Some(0.0));
        control
            .set(EqualizerSettings {
                mid_db: -6.0,
                ..EqualizerSettings::default()
            })
            .unwrap();
        output.by_ref().take(1_920).for_each(drop);
        let samples: Vec<_> = output.take(1_920).collect();
        let (frames, remainder) = samples.as_chunks::<2>();
        assert!(remainder.is_empty());
        assert!(frames.iter().all(|[_, right]| right.abs() < 1e-7));
        let filtered = rms(frames.iter().map(|[left, _]| *left), 960);
        assert!((filtered / flat - 0.501).abs() < 0.03);
    }

    #[test]
    fn ten_band_presets_and_live_switching_preserve_three_band_compatibility() {
        let control = Control::default();
        assert_eq!(control.preset(), EqualizerPreset::Flat);
        let rock = EqualizerPreset::Rock.settings();
        control.set_10(rock, EqualizerPreset::Rock).unwrap();
        assert_eq!(control.preset(), EqualizerPreset::Rock);
        assert_eq!(control.settings_10(), rock);
        assert_eq!(control.settings().bass_db, rock.bands_db[2]);

        let mut output = Equalized::new(sine(1_000.0, false), &control);
        let sample_count = output.by_ref().take(512).count();
        assert_eq!(sample_count, 512);

        let three = EqualizerSettings {
            bass_db: 4.0,
            mid_db: -2.0,
            treble_db: 1.0,
        };
        control.set(three).unwrap();
        assert_eq!(control.settings(), three);
        assert_eq!(control.preset(), EqualizerPreset::Custom);
        assert!(
            control
                .set_10(
                    Equalizer10Settings::from_bands([15.0; 10]),
                    EqualizerPreset::Custom
                )
                .is_err()
        );
    }
}
