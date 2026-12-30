use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::time::Duration;

use rodio::{ChannelCount, Sample, SampleRate, Source};

const AHEAD_SECONDS: u64 = 12;
const HISTORY_SECONDS: u64 = 8;
const NO_SEEK: u64 = u64::MAX;

#[derive(Clone)]
struct PcmBlock {
    first_frame: u64,
    end_frame: u64,
    samples: Arc<[Sample]>,
}

impl PcmBlock {
    fn contains(&self, frame: u64) -> bool {
        (self.first_frame..self.end_frame).contains(&frame)
    }
}

#[derive(Default)]
struct Blocks {
    decoded: VecDeque<PcmBlock>,
    end_frame: u64,
    // Some records the end of the decoder, including whether it failed.
    end: Option<bool>,
}

impl Blocks {
    fn at(&self, frame: u64) -> Option<PcmBlock> {
        self.decoded
            .iter()
            .find(|block| block.contains(frame))
            .cloned()
    }

    fn push(&mut self, samples: Arc<[Sample]>, channels: u64) -> PcmBlock {
        let block = PcmBlock {
            first_frame: self.end_frame,
            end_frame: self.end_frame + samples.len() as u64 / channels,
            samples,
        };
        self.end_frame = block.end_frame;
        self.decoded.push_back(block.clone());
        block
    }
}

enum FrameSelection {
    Buffered(PcmBlock, u64),
    Pending,
    End(bool),
}

pub(super) struct PcmWindow {
    blocks: Mutex<Blocks>,
    space_available: Condvar,
    cursor: AtomicU64,
    seek: AtomicU64,
    closed: AtomicBool,
    channels: u64,
    rate: u64,
}

impl PcmWindow {
    pub(super) fn wait_for_capacity(&self) -> bool {
        let mut blocks = self.blocks.lock().unwrap();
        while !self.closed.load(Ordering::Acquire) {
            // Keep the old playhead and any pending backward destination alive
            // until the mixer applies the seek on a complete frame boundary.
            let cursor = self.cursor.load(Ordering::Acquire);
            let oldest_playhead = cursor.min(self.seek.load(Ordering::Acquire));
            let keep_from = oldest_playhead.saturating_sub(self.rate * HISTORY_SECONDS);
            while blocks
                .decoded
                .front()
                .is_some_and(|block| block.end_frame <= keep_from)
            {
                blocks.decoded.pop_front();
            }
            if blocks.end_frame.saturating_sub(oldest_playhead) < self.rate * AHEAD_SECONDS {
                return true;
            }
            // A mixer drop never locks this mutex. The timeout also covers a
            // drop notification received immediately before entering the wait.
            (blocks, _) = self
                .space_available
                .wait_timeout(blocks, Duration::from_millis(100))
                .unwrap();
        }
        false
    }

    pub(super) fn push(&self, samples: Vec<Sample>) {
        let samples = samples.into();
        self.blocks.lock().unwrap().push(samples, self.channels);
    }

    pub(super) fn finish(&self, failed: bool) {
        self.blocks.lock().unwrap().end = Some(failed);
    }

    pub(super) fn try_seek(&self, offset: Duration) -> bool {
        let target = offset.as_nanos() * u128::from(self.rate) / 1_000_000_000;
        let Ok(target) = u64::try_from(target) else {
            return false;
        };
        let blocks = self.blocks.lock().unwrap();
        if self.closed.load(Ordering::Acquire)
            || !blocks
                .decoded
                .front()
                .is_some_and(|block| target >= block.first_frame)
            || target >= blocks.end_frame
        {
            return false;
        }
        self.seek.store(target, Ordering::Release);
        true
    }

    pub(super) fn position_samples(&self) -> u64 {
        let requested = self.seek.load(Ordering::Acquire);
        if requested == NO_SEEK {
            self.playhead_samples()
        } else {
            requested * self.channels
        }
    }

    pub(super) fn cancel_seek(&self) {
        let _blocks = self.blocks.lock().unwrap();
        self.seek.store(NO_SEEK, Ordering::Release);
    }

    pub(super) fn playhead_samples(&self) -> u64 {
        self.cursor.load(Ordering::Acquire) * self.channels
    }

    fn select(&self, frame: u64) -> FrameSelection {
        let blocks = match self.blocks.try_lock() {
            Ok(blocks) => blocks,
            Err(TryLockError::WouldBlock) => return FrameSelection::Pending,
            Err(TryLockError::Poisoned(_)) => {
                self.closed.store(true, Ordering::Release);
                return FrameSelection::End(true);
            }
        };
        let requested = self.seek.load(Ordering::Acquire);
        let frame = if requested == NO_SEEK {
            frame
        } else {
            requested
        };
        if let Some(block) = blocks.at(frame) {
            if requested != NO_SEEK {
                self.cursor.store(frame, Ordering::Release);
                self.seek.store(NO_SEEK, Ordering::Release);
            }
            self.space_available.notify_one();
            FrameSelection::Buffered(block, frame)
        } else if let Some(failed) = blocks.end {
            self.closed.store(true, Ordering::Release);
            FrameSelection::End(failed)
        } else {
            FrameSelection::Pending
        }
    }
}

pub(super) struct BufferedPcm {
    pub(super) window: Arc<PcmWindow>,
    pub(super) data: bool,
    pub(super) failed: bool,
    current: PcmBlock,
    frame: u64,
    sample_in_frame: u16,
    channels: ChannelCount,
    rate: SampleRate,
}

impl BufferedPcm {
    pub(super) fn new(first: Vec<Sample>, (channels, rate): (ChannelCount, SampleRate)) -> Self {
        let mut blocks = Blocks::default();
        let channels_per_frame = u64::from(channels.get());
        let current = blocks.push(first.into(), channels_per_frame);
        Self {
            window: Arc::new(PcmWindow {
                blocks: Mutex::new(blocks),
                space_available: Condvar::new(),
                cursor: AtomicU64::new(0),
                seek: AtomicU64::new(NO_SEEK),
                closed: AtomicBool::new(false),
                channels: channels_per_frame,
                rate: u64::from(rate.get()),
            }),
            data: true,
            failed: false,
            current,
            frame: 0,
            sample_in_frame: 0,
            channels,
            rate,
        }
    }
}

impl Drop for BufferedPcm {
    fn drop(&mut self) {
        self.window.closed.store(true, Ordering::Release);
        self.window.space_available.notify_one();
    }
}

impl Iterator for BufferedPcm {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.sample_in_frame == 0 {
            self.data = true;
            if self.window.seek.load(Ordering::Acquire) != NO_SEEK
                || !self.current.contains(self.frame)
            {
                match self.window.select(self.frame) {
                    FrameSelection::Buffered(block, frame) => {
                        self.current = block;
                        self.frame = frame;
                    }
                    FrameSelection::Pending => self.data = false,
                    FrameSelection::End(failed) => {
                        self.failed = failed;
                        return None;
                    }
                }
            }
        }

        let sample = if self.data {
            let frame_offset = (self.frame - self.current.first_frame) as usize;
            self.current.samples[frame_offset * usize::from(self.channels.get())
                + usize::from(self.sample_in_frame)]
        } else {
            0.0
        };
        self.sample_in_frame += 1;
        if self.sample_in_frame == self.channels.get() {
            self.sample_in_frame = 0;
            if self.data {
                self.frame += 1;
                self.window.cursor.store(self.frame, Ordering::Release);
            }
        }
        Some(sample)
    }
}

impl Source for BufferedPcm {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
