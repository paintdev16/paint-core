use rodio::Source;
use rodio::buffer::SamplesBuffer;
use wsola::{Error, TimeStretch};

use super::{LocalPlaybackError, MAX_TRACK_SAMPLES};

pub(super) fn stretch(
    mut source: SamplesBuffer,
    tempo: f32,
) -> Result<SamplesBuffer, LocalPlaybackError> {
    let channels = source.channels();
    let sample_rate = source.sample_rate();
    let channel_count = usize::from(channels.get());
    if channel_count > 2 || !(8_000..=48_000).contains(&sample_rate.get()) {
        return Err(LocalPlaybackError::PitchFormat);
    }
    if !source.len().is_multiple_of(channel_count) {
        return Err(Error::UnalignedInput {
            len: source.len(),
            channels,
        }
        .into());
    }
    let frames = source.len() / channel_count;
    let target_frames = (frames as f64 / f64::from(tempo)).round().max(1.0) as usize;
    let target_samples = target_frames * channel_count;
    if target_samples > 2 * MAX_TRACK_SAMPLES {
        return Err(LocalPlaybackError::PitchTooLarge);
    }

    let mut processor = TimeStretch::new(sample_rate, channels)?;
    processor.set_tempo(tempo);
    let hop = processor.min_output_buff_size();
    let mut input = Vec::with_capacity(hop * 8);
    let mut block = vec![0.0; hop * 4];
    let mut output = Vec::with_capacity(target_samples);
    while source.len() > 0 && output.len() < target_samples {
        input.clear();
        input.extend(source.by_ref().take(hop * 8));
        processor.push(&input);
        pull_available(&mut processor, &mut block, &mut output, target_samples)?;
    }
    if output.len() < target_samples {
        // Give the final window room to finish, including sources shorter than one frame.
        input.clear();
        input.resize(hop * 2, 0.0);
        processor.push(&input);
        processor.set_draining();
        pull_available(&mut processor, &mut block, &mut output, target_samples)?;
    }
    output.resize(target_samples, 0.0);
    Ok(SamplesBuffer::new(channels, sample_rate, output))
}

fn pull_available(
    processor: &mut TimeStretch,
    block: &mut [f32],
    output: &mut Vec<f32>,
    target: usize,
) -> Result<(), Error> {
    while output.len() < target {
        match processor.pull(block) {
            Ok(written) if written > 0 => {
                let keep = written.min(target - output.len());
                output.extend_from_slice(&block[..keep]);
            }
            Ok(_) | Err(Error::NotEnoughInput) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use super::*;

    #[test]
    fn stretching_stereo_keeps_channels_aligned_and_doubles_the_length() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let samples: Vec<_> = (0..800)
            .flat_map(|frame| {
                let sample = (frame as f32 * std::f32::consts::TAU * 440.0 / 8_000.0).sin();
                [sample, -sample]
            })
            .collect();
        let output = stretch(SamplesBuffer::new(channels, rate, samples), 0.5).unwrap();
        assert_eq!(output.channels(), channels);
        assert_eq!(output.sample_rate(), rate);
        assert_eq!(output.len(), 3_200);
        let samples: Vec<_> = output.collect();
        assert!(samples.iter().any(|sample| sample.abs() > 0.5));
        let (frames, remainder) = samples.as_chunks::<2>();
        assert!(remainder.is_empty());
        assert!(
            frames
                .iter()
                .all(|[left, right]| (left + right).abs() < 1e-6)
        );
    }
}
