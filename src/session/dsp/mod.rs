//! Real-time global DSP chain (`Bass -> Stereo -> Reverb -> Limiter -> Spectrum`)
//! and streaming tempo/pitch processor matching `grapedjuice/aeri`'s `src/audio/*`.

pub mod bass;
pub mod limiter;
pub mod reverb;
pub mod spectrum;
pub mod stereo;
pub mod tempo;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub use bass::{Bass, BassParams};
pub use limiter::Limiter;
pub use reverb::{Reverb, ReverbParams, RoomSize};
pub use spectrum::{BARS as SPECTRUM_BARS, Bars as SpectrumBars, Spectrum};
pub use stereo::{Crossfeed, Stereo, StereoParams, StereoSettings};
pub use tempo::{SpeedControl, TempoSource};

/// Shared lock-free controls exposed by `AacQueue`.
pub struct DspControls {
    pub bass: Arc<BassParams>,
    pub stereo: Arc<StereoParams>,
    pub reverb: Arc<ReverbParams>,
    pub limiter_enabled: Arc<AtomicBool>,
    pub spectrum_enabled: Arc<AtomicBool>,
    pub spectrum_bars: Arc<SpectrumBars>,
}

impl Default for DspControls {
    fn default() -> Self {
        Self {
            bass: Arc::new(BassParams::default()),
            stereo: Arc::new(StereoParams::default()),
            reverb: Arc::new(ReverbParams::default()),
            limiter_enabled: Arc::new(AtomicBool::new(false)),
            spectrum_enabled: Arc::new(AtomicBool::new(false)),
            spectrum_bars: Arc::new(std::array::from_fn(|_| AtomicU32::new(0))),
        }
    }
}

impl DspControls {
    pub fn snapshot_spectrum(&self) -> [f32; SPECTRUM_BARS] {
        std::array::from_fn(|i| f32::from_bits(self.spectrum_bars[i].load(Ordering::Relaxed)))
    }
}

/// Output-thread DSP processor running over interleaved frames.
pub struct GlobalDsp {
    bass: Bass,
    stereo: Stereo,
    reverb: Reverb,
    limiter: Limiter,
    spectrum: Spectrum,
    spectrum_enabled: Arc<AtomicBool>,
    spectrum_bars: Arc<SpectrumBars>,
    limiter_on: Arc<AtomicBool>,
}

impl GlobalDsp {
    pub fn new(controls: &DspControls, rate: u32, channels: u16) -> Self {
        Self {
            bass: Bass::new(Arc::clone(&controls.bass), rate, channels),
            stereo: Stereo::new(Arc::clone(&controls.stereo), rate),
            reverb: Reverb::new(Arc::clone(&controls.reverb), rate),
            limiter: Limiter::new(Arc::clone(&controls.limiter_enabled), rate, channels),
            spectrum: Spectrum::new(rate, channels),
            spectrum_enabled: Arc::clone(&controls.spectrum_enabled),
            spectrum_bars: Arc::clone(&controls.spectrum_bars),
            limiter_on: Arc::clone(&controls.limiter_enabled),
        }
    }

    /// Returns `true` when every stage is completely idle/disabled so callers can pass
    /// samples straight through without frame-buffering delay.
    pub fn is_bypassed(&self) -> bool {
        self.bass_is_idle()
            && self.stereo_is_idle()
            && self.reverb_is_idle()
            && !self.limiter.is_active()
            && !self.limiter_on.load(Ordering::Relaxed)
            && !self.spectrum_enabled.load(Ordering::Relaxed)
    }

    fn bass_is_idle(&self) -> bool {
        !self.bass.is_active()
    }

    fn stereo_is_idle(&self) -> bool {
        self.stereo.is_idle()
    }

    fn reverb_is_idle(&self) -> bool {
        self.reverb.is_idle()
    }

    /// Processes a whole interleaved frame in place (preserving exact channel layout).
    pub fn process_frame(&mut self, frame: &mut [f32]) {
        let bass_on = self.bass.process(frame);
        let stereo_boost = self.stereo.process(frame);
        let reverb_on = self.reverb.process(frame);
        if bass_on || stereo_boost || reverb_on {
            self.limiter.boost();
        }
        if self.limiter.is_active() || self.limiter_on.load(Ordering::Relaxed) {
            for (c, sample) in frame.iter_mut().enumerate() {
                *sample = self.limiter.process(*sample, c);
            }
        }
        if self.spectrum_enabled.load(Ordering::Relaxed) {
            for sample in frame.iter() {
                self.spectrum.push(*sample, &self.spectrum_bars);
            }
        }
    }
}
