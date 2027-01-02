//! Audio-based alignment for seamless `Improve` stream swaps.
//!
//! Mirrors `grapedjuice/aeri`'s `src/audio/improve/align.rs`: two encodings of the same
//! recording can differ slightly in leading silence or codec priming. Before switching
//! from a progressive stream to HLS, decode a short stretch of each *strictly from memory*
//! (never triggering network fetches or blocking on downloads), align first by 10 ms RMS
//! loudness envelope and then by 4 kHz waveform normalized correlation with parabolic
//! interpolation, and decline the swap when quiet, steady, repetitive, or unrelated.

use std::time::Duration;

use rodio::Source;

use crate::hls_audio::HlsSource;
use crate::native_range::RangeSource;

/// Length of the playing stream matched starting at `at`.
pub(crate) const OLD_WINDOW: Duration = Duration::from_secs(4);
/// Maximum shift searched on either side of `at`.
pub(crate) const SPAN: Duration = Duration::from_millis(3500);
/// Preferred search radius first: silence/priming rarely exceeds this, whereas a musical
/// bar is usually longer.
const NEAR: f64 = 0.5;
/// Coarse envelope step (10 ms).
const STEP: f64 = 0.010;
/// Fine waveform sample rate and search radius around the coarse peak.
const FINE_RATE: f64 = 4000.0;
const FINE_SPAN: f64 = 0.020;
/// Minimum normalized correlation required for a valid match.
const ALIKE: f32 = 0.7;
/// Another peak separated by more than `APART` and at least `AS_GOOD` of the best marks
/// repeating music where a bar-aligned slip is possible.
const APART: f64 = 0.050;
const AS_GOOD: f32 = 0.9;
/// Minimum RMS (~ -50 dBFS) for alignment.
const QUIET: f32 = 0.003;
/// Minimum loudness variation ratio (stddev / mean) to rule out drones/held notes.
const STEADY: f32 = 0.05;

/// Why two streams could not be aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsure {
    /// Ambiguous, quiet, or not buffered at this timestamp; trying slightly later may work.
    Here(&'static str),
    /// Cannot align at all (unrelated audio or unusable stream).
    Never(&'static str),
}

/// Mono PCM snippet starting at `start` seconds inside its stream.
pub(crate) struct Clip {
    pub samples: Vec<f32>,
    pub rate: u32,
    pub start: f64,
}

/// Total duration read from the candidate stream around `at`.
pub(crate) fn stretch(at: Duration) -> Duration {
    (at - at.saturating_sub(SPAN)) + OLD_WINDOW + SPAN
}

/// Computes how many seconds later (`> 0`) or earlier (`< 0`) the recording sits in
/// `hls` relative to `range`, inspecting only bytes/segments already held in memory.
pub(crate) fn offset_range_to_hls(
    range: &RangeSource,
    hls: &HlsSource,
    at: Duration,
) -> Result<f64, Unsure> {
    if range.is_evicted() {
        return Err(Unsure::Here(
            "el stream actual no conserva este tramo en memoria",
        ));
    }
    let old_reader = range.in_memory_reader();
    let old_decoder = rodio::Decoder::new(old_reader)
        .map_err(|_| Unsure::Here("el stream actual no está en memoria aquí"))?;
    let old = clip(old_decoder, at, OLD_WINDOW)
        .ok_or(Unsure::Here("el stream actual no está en memoria aquí"))?;

    let from = at.saturating_sub(SPAN);
    let new_decoder = hls
        .open_decoder_in_memory(from)
        .map_err(|_| Unsure::Here("el nuevo stream HLS no está en memoria aquí"))?;
    let new = clip(new_decoder, Duration::ZERO, stretch(at))
        .map(|c| Clip {
            start: from.as_secs_f64(),
            ..c
        })
        .ok_or(Unsure::Here("el nuevo stream HLS no está en memoria aquí"))?;

    offset_of(&old, &new)
}

/// Collects `len` seconds of mono audio from `source` starting `from` seconds ahead.
fn clip<S>(mut source: S, from: Duration, len: Duration) -> Option<Clip>
where
    S: Source + Iterator<Item = f32>,
{
    if !from.is_zero() && source.try_seek(from).is_err() {
        return None;
    }
    let channels = usize::from(source.channels().get().max(1));
    let rate = source.sample_rate().get();
    let frames = (len.as_secs_f64() * f64::from(rate)) as usize;
    let mut samples = Vec::with_capacity(frames);
    let mut frame = Vec::with_capacity(channels);
    for sample in source.by_ref() {
        frame.push(sample);
        if frame.len() == channels {
            samples.push(frame.iter().sum::<f32>() / channels as f32);
            frame.clear();
            if samples.len() == frames {
                break;
            }
        }
    }
    (samples.len() == frames).then_some(Clip {
        samples,
        rate,
        start: from.as_secs_f64(),
    })
}

/// Finds how many seconds later `old` occurs inside `new` (`new` covers `old` ± `SPAN`).
pub(crate) fn offset_of(old: &Clip, new: &Clip) -> Result<f64, Unsure> {
    let rms =
        (old.samples.iter().map(|s| s * s).sum::<f32>() / old.samples.len().max(1) as f32).sqrt();
    if !rms.is_finite() {
        return Err(Unsure::Never(
            "el stream actual no decodifica a audio válido",
        ));
    }
    if rms < QUIET {
        return Err(Unsure::Here("el audio está demasiado bajo aquí"));
    }

    let (o, n) = (loudness(old), loudness(new));
    let mean = o.iter().sum::<f32>() / o.len().max(1) as f32;
    let spread = (o.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / o.len().max(1) as f32).sqrt();
    if spread < STEADY * mean {
        return Err(Unsure::Here("la intensidad no varía aquí"));
    }
    if n.len() < o.len() {
        return Err(Unsure::Never("muestra insuficiente en el nuevo stream"));
    }

    let rough: Vec<f32> = (0..=n.len() - o.len())
        .map(|k| alike(&o, &n[k..k + o.len()]))
        .collect();
    let offset_at = |k: usize| new.start + k as f64 * STEP - old.start;
    let apart = (APART / STEP).round() as usize;
    let is_peak = |k: usize| {
        (k == 0 || rough[k - 1] <= rough[k])
            && rough.get(k + 1).is_none_or(|&next| next <= rough[k])
    };
    let best_of = |among: &dyn Fn(usize) -> bool| -> Result<(usize, f32), &'static str> {
        let (best, r) = (0..rough.len())
            .filter(|&k| among(k))
            .map(|k| (k, rough[k]))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .ok_or("muestra insuficiente en el nuevo stream")?;
        if r < ALIKE {
            return Err("no suena parecido al stream actual");
        }
        if (0..rough.len())
            .any(|k| among(k) && k.abs_diff(best) > apart && is_peak(k) && rough[k] >= AS_GOOD * r)
        {
            return Err("la música se repite aquí");
        }
        Ok((best, r))
    };

    let anywhere = best_of(&|_| true);
    let near = best_of(&|k| offset_at(k).abs() <= NEAR)
        .ok()
        .filter(|&(_, r)| rough.iter().all(|&far| far < r / AS_GOOD));
    let best = match (near, anywhere) {
        (Some((best, _)), _) | (None, Ok((best, _))) => best,
        (None, Err(why)) => {
            return Err(if why == "la música se repite aquí" {
                Unsure::Here(why)
            } else {
                Unsure::Never(why)
            });
        }
    };
    let rough_offset = offset_at(best);

    // Fine alignment on 4 kHz downsampled waveforms around the coarse match.
    let (o, n) = (coarser(old), coarser(new));
    let base = ((old.start + rough_offset - new.start) * FINE_RATE).round() as i64;
    let span = (FINE_SPAN * FINE_RATE).round() as i64;
    let fine: Vec<(i64, f32)> = (base - span..=base + span)
        .filter(|&d| d >= 0 && d as usize + o.len() <= n.len())
        .map(|d| (d, alike(&o, &n[d as usize..d as usize + o.len()])))
        .collect();
    let at = (0..fine.len())
        .max_by(|&a, &b| fine[a].1.total_cmp(&fine[b].1))
        .ok_or(Unsure::Never("muestra insuficiente en el nuevo stream"))?;
    let (d, r) = fine[at];
    if r < ALIKE {
        return Err(Unsure::Never("la forma de onda no coincide"));
    }

    // Parabolic interpolation for sub-sample precision at `FINE_RATE`.
    let between = match (
        at.checked_sub(1).map(|i| fine[i].1),
        fine.get(at + 1).map(|f| f.1),
    ) {
        (Some(before), Some(after)) if before + after - 2.0 * r < 0.0 => {
            (0.5 * (before - after) / (before - 2.0 * r + after)).clamp(-0.5, 0.5) as f64
        }
        _ => 0.0,
    };
    Ok(new.start + (d as f64 + between) / FINE_RATE - old.start)
}

fn loudness(clip: &Clip) -> Vec<f32> {
    let step = (f64::from(clip.rate) * STEP).round().max(1.0) as usize;
    clip.samples
        .chunks_exact(step)
        .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / step as f32).sqrt())
        .collect()
}

fn coarser(clip: &Clip) -> Vec<f32> {
    let n = (clip.samples.len() as f64 * FINE_RATE / f64::from(clip.rate)) as usize;
    let (mut sums, mut counts) = (vec![0.0f32; n], vec![0u32; n]);
    for (i, s) in clip.samples.iter().enumerate() {
        let bin = (i as f64 * FINE_RATE / f64::from(clip.rate)) as usize;
        if bin < n {
            sums[bin] += s;
            counts[bin] += 1;
        }
    }
    sums.iter()
        .zip(&counts)
        .map(|(s, &c)| if c == 0 { 0.0 } else { s / c as f32 })
        .collect()
}

/// Normalized Pearson correlation in `[-1, 1]`; returns `0.0` for silence or NaN.
pub(crate) fn alike(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len() as f32;
    if n == 0.0 {
        return 0.0;
    }
    let (ma, mb) = (a.iter().sum::<f32>() / n, b.iter().sum::<f32>() / n);
    let (mut ab, mut aa, mut bb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (x - ma, y - mb);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    let r = ab / (aa * bb).sqrt();
    if aa <= f32::EPSILON || bb <= f32::EPSILON || !r.is_finite() {
        0.0
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tune(Vec<(f64, f64, f64, f64)>);

    impl Tune {
        fn new(seed: u64, secs: f64) -> Self {
            let mut rng = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut next = || {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (rng >> 33) as f64 / (1u64 << 31) as f64
            };
            let (mut notes, mut start) = (Vec::new(), 0.0);
            while start < secs {
                let (len, hz, level) = (
                    0.08 + 0.12 * next(),
                    200.0 + 1300.0 * next(),
                    0.1 + 0.4 * next(),
                );
                notes.push((start, len, hz, level));
                start += len;
            }
            Self(notes)
        }

        fn at(&self, t: f64, period: Option<f64>) -> f32 {
            let t = period.map_or(t, |p| t.rem_euclid(p));
            let i = self.0.partition_point(|n| n.0 <= t);
            let Some(&(start, len, hz, level)) = i
                .checked_sub(1)
                .and_then(|i| self.0.get(i))
                .filter(|_| t >= 0.0)
            else {
                return 0.0;
            };
            let into = t - start;
            let fade = (into / 0.005).min((len - into) / 0.005).clamp(0.0, 1.0);
            ((std::f64::consts::TAU * hz * into).sin() * level * fade) as f32
        }
    }

    fn clip_of(f: impl Fn(f64) -> f32, rate: u32, from: f64, secs: f64) -> Clip {
        let samples = (0..(secs * f64::from(rate)) as usize)
            .map(|i| f(from + i as f64 / f64::from(rate)))
            .collect();
        Clip {
            samples,
            rate,
            start: from,
        }
    }

    fn both(at: f64, late: f64, level: f32, rate: u32) -> (Clip, Clip) {
        let tune = Tune::new(1, 60.0);
        let old = clip_of(|t| tune.at(t, None), 48_000, at, OLD_WINDOW.as_secs_f64());
        let from = (at - SPAN.as_secs_f64()).max(0.0);
        let new = clip_of(
            |t| tune.at(t - late, None) * level,
            rate,
            from,
            at - from + OLD_WINDOW.as_secs_f64() + SPAN.as_secs_f64(),
        );
        (old, new)
    }

    #[test]
    fn aligns_offset_across_levels_and_sample_rates_to_within_a_millisecond() {
        for (late, level, rate) in [
            (0.037, 1.0, 48_000),
            (0.4, 1.0, 48_000),
            (2.6, 1.0, 48_000),
            (-0.9, 1.0, 48_000),
            (0.0123, 0.3, 48_000),
            (0.4, 1.0, 44_100),
            (-1.7, 0.5, 44_100),
        ] {
            let (old, new) = both(20.0, late, level, rate);
            let found = offset_of(&old, &new).expect("should align");
            assert!(
                (found - late).abs() < 0.001,
                "{late} at {rate}Hz lv={level}: {found}"
            );
        }
    }

    #[test]
    fn repeating_bars_align_near_or_reject_as_ambiguous() {
        let bar = Tune::new(4, 2.0);
        let bars = |late: f64| {
            let bar = &bar;
            move |t: f64| bar.at(t - late, Some(2.0))
        };
        let old = clip_of(bars(0.0), 48_000, 20.0, 4.0);
        let found = offset_of(&old, &clip_of(bars(0.04), 48_000, 16.5, 11.0)).unwrap();
        assert!((found - 0.04).abs() < 0.001, "{found}");
        match offset_of(&old, &clip_of(bars(1.2), 48_000, 16.5, 11.0)) {
            Ok(found) => assert!((found - 1.2).abs() < 0.001, "{found}"),
            Err(why) => assert_eq!(why, Unsure::Here("la música se repite aquí")),
        }
    }

    #[test]
    fn rejects_nan_quiet_steady_repeating_and_unrelated_audio() {
        assert_eq!(alike(&[f32::NAN, 1.0, 2.0], &[1.0, 2.0, 3.0]), 0.0);
        let (mut old, new) = both(20.0, 0.4, 1.0, 48_000);
        old.samples[100] = f32::NAN;
        assert!(matches!(offset_of(&old, &new), Err(Unsure::Never(_))));

        let (old, new) = both(20.0, 0.4, 1.0, 48_000);
        let quiet = Clip {
            samples: old.samples.iter().map(|s| s * 0.002).collect(),
            ..old
        };
        assert!(matches!(offset_of(&quiet, &new), Err(Unsure::Here(_))));

        let held = clip_of(
            |t| (std::f64::consts::TAU * 440.0 * t).sin() as f32 * 0.4,
            48_000,
            20.0,
            4.0,
        );
        let held_too = clip_of(
            |t| (std::f64::consts::TAU * 440.0 * t).sin() as f32 * 0.4,
            48_000,
            16.5,
            11.0,
        );
        assert!(matches!(offset_of(&held, &held_too), Err(Unsure::Here(_))));

        let bar = Tune::new(3, 1.0);
        let bars = |late: f64| {
            let bar = &bar;
            move |t: f64| bar.at(t - late, Some(0.5))
        };
        assert!(matches!(
            offset_of(
                &clip_of(bars(0.0), 48_000, 20.0, 4.0),
                &clip_of(bars(0.3), 48_000, 16.5, 11.0)
            ),
            Err(Unsure::Here(_))
        ));

        let other_tune = Tune::new(2, 60.0);
        let other = clip_of(|t| other_tune.at(t, None), 48_000, 16.5, 11.0);
        assert!(matches!(offset_of(&old, &other), Err(Unsure::Never(_))));
    }
}
