//! Progressive packed-ADTS HLS (`itag 234` AAC-LC) and MPEG-TS audio stream for
//! networks where YouTube cuts progressive `VISIONOS` file URLs off at 1 MiB (~1:04)
//! and for live broadcasts.
//!
//! Features:
//! - `WORKERS = 4` concurrent segment downloads with `20s` per-chunk stall timeouts.
//! - Secondary googlevideo cluster fallback (`second_host`).
//! - VOD URL refresh via [`HlsRefresher`] on `401`/`403`/`404`/`410`.
//! - Live HLS playlist polling (growing playlists without `#EXT-X-ENDLIST`).
//! - Optional MPEG-TS audio extraction (`mpeg2ts-reader`) for muxed variants.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use mpeg2ts_reader::StreamType;
use mpeg2ts_reader::demultiplex::{
    self, Demultiplex, FilterChangeset, FilterRequest, NullPacketFilter, PatPacketFilter,
    PmtPacketFilter,
};
use mpeg2ts_reader::packet::{Packet as TsPacket, Pid};
use mpeg2ts_reader::pes::{ElementaryStreamConsumer, PesContents, PesHeader, PesPacketFilter};
use reqwest::{Client, StatusCode, Url};
use rodio::{ChannelCount, Sample, SampleRate, Source};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet;
use symphonia::default::codecs::AacDecoder;
use tokio::sync::Notify;
use tokio::task::JoinSet;

const MAX_SEGMENT_BYTES: usize = 4 * 1024 * 1024;
const WORKERS: usize = 4;
const AHEAD_SEGMENTS: usize = 6;
const HEAD_SEGMENTS: usize = 2;
const MAX_READY_SEGMENTS: usize = 16;
const FETCH_ATTEMPTS: usize = 4;
const MAX_URL_REFRESHES: usize = 2;
const RETRY_DELAY: Duration = Duration::from_millis(200);
const STALL_TIMEOUT: Duration = if cfg!(target_os = "android") {
    Duration::from_secs(10)
} else {
    Duration::from_secs(20)
};
const WAIT_TIMEOUT: Duration = if cfg!(target_os = "android") {
    Duration::from_secs(15)
} else {
    Duration::from_secs(30)
};
const MAX_REDIRECTS: usize = 2;
const MAX_LIVE_POLL_FAILURES: usize = 6;

const RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Callback that re-resolves fresh VOD HLS segment URLs when signed URLs expire.
pub(crate) type HlsRefresher =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Vec<(f64, Url)>>> + Send>> + Send + Sync>;

/// Callback that re-resolves a fresh live media playlist URL when the current one expires.
pub(crate) type LivePlaylistRefresher =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Url>> + Send>> + Send + Sync>;

/// Configuration for a growing live HLS playlist.
#[derive(Clone)]
pub(crate) struct HlsLiveConfig {
    pub media_url: Url,
    pub media_sequence: u64,
    pub target_duration: Duration,
    /// Explicit MPEG-TS container flag for live broadcasts (matching `aeri`'s `LiveHls`).
    pub transport_stream: bool,
    pub refresher: Option<LivePlaylistRefresher>,
}

/// Parsed HLS media playlist returned by live polling or refresh.
#[derive(Debug, Clone)]
pub(crate) struct ParsedHlsPlaylist {
    pub segments: Vec<(f64, Url)>,
    pub total_secs: f64,
    pub media_sequence: u64,
    pub target_duration_secs: f64,
    pub transport_stream: bool,
    pub ended: bool,
}

/// Validated VOD HLS playlist matching Safari's packed-audio / MPEG-TS expectations.
#[derive(Debug, Clone)]
pub(crate) struct SafariPlaylist {
    pub segments: Vec<(f64, Url)>,
    pub duration: Duration,
}

/// Owning handle for a background HLS segment downloader.
#[derive(Clone)]
pub(crate) struct HlsSource {
    owner: Arc<HlsOwner>,
    loudness_db: Option<f32>,
}

struct HlsOwner(Arc<HlsShared>);

impl Drop for HlsOwner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct HlsShared {
    duration: Option<Duration>,
    live: Option<HlsLiveConfig>,
    transport_stream: bool,
    state: Mutex<HlsState>,
    available: Condvar,
    work: Notify,
    failed: AtomicBool,
}

struct HlsState {
    cancelled: bool,
    failed: bool,
    ended: bool,
    url_generation: u64,
    segments: Vec<(f64, Url)>,
    cursor: usize,
    ready: BTreeMap<usize, Vec<u8>>,
    in_flight: HashSet<usize>,
    /// Last live media sequence number already queued.
    live_next_seq: u64,
    /// When `true`, limits prefetch download to `HEAD_SEGMENTS`.
    head_only: bool,
}

impl HlsShared {
    fn cancel(&self) {
        self.state.lock().unwrap().cancelled = true;
        self.available.notify_all();
        self.work.notify_waiters();
    }
}

impl HlsSource {
    #[allow(dead_code)]
    pub(crate) fn new(
        client: Client,
        segments: Vec<(f64, Url)>,
        duration: Option<Duration>,
        start_segment: usize,
    ) -> Self {
        Self::with_options(client, segments, duration, start_segment, false, None, None)
    }

    pub(crate) fn with_options(
        client: Client,
        segments: Vec<(f64, Url)>,
        duration: Option<Duration>,
        start_segment: usize,
        transport_stream: bool,
        refresher: Option<HlsRefresher>,
        live: Option<HlsLiveConfig>,
    ) -> Self {
        let initial_ended = live.is_none();
        let live_next_seq = live.as_ref().map_or(0, |cfg| {
            cfg.media_sequence.saturating_add(segments.len() as u64)
        });
        let shared = Arc::new(HlsShared {
            duration,
            live: live.clone(),
            transport_stream,
            state: Mutex::new(HlsState {
                cancelled: false,
                failed: false,
                ended: initial_ended,
                url_generation: 0,
                segments,
                cursor: start_segment,
                ready: BTreeMap::new(),
                in_flight: HashSet::new(),
                live_next_seq,
                head_only: false,
            }),
            available: Condvar::new(),
            work: Notify::new(),
            failed: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        let refresh_lock = Arc::new(tokio::sync::Mutex::new(()));
        let worker_client = client.clone();
        tokio::spawn(async move {
            run_hls_workers(worker_shared, worker_client, refresher, refresh_lock).await;
        });
        if let Some(live_cfg) = live {
            let poll_shared = Arc::clone(&shared);
            tokio::spawn(async move {
                run_live_poller(poll_shared, client, live_cfg).await;
            });
        }
        Self {
            owner: Arc::new(HlsOwner(shared)),
            loudness_db: None,
        }
    }

    pub(crate) fn with_loudness_db(mut self, loudness_db: Option<f32>) -> Self {
        self.loudness_db = loudness_db;
        self
    }

    pub(crate) fn loudness_db(&self) -> Option<f32> {
        self.loudness_db
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.owner.0.duration
    }

    pub(crate) fn is_live(&self) -> bool {
        self.owner.0.live.is_some()
    }

    pub(crate) fn cancel(&self) {
        self.owner.0.cancel();
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.owner.0.failed.load(Ordering::Acquire)
    }

    /// Limits prefetch download to `HEAD_SEGMENTS` until promoted to active playback.
    pub(crate) fn set_head_only(&self, head_only: bool) {
        let mut state = self.owner.0.state.lock().unwrap();
        state.head_only = head_only;
        if !head_only {
            self.owner.0.work.notify_waiters();
        }
    }

    /// Returns contiguous buffered seconds ahead of `at` (or `f64::INFINITY` when all
    /// remaining segments of an ended playlist are already ready in memory).
    pub(crate) fn buffered_ahead_secs(&self, at: Duration) -> f64 {
        let state = self.owner.0.state.lock().unwrap();
        if state.segments.is_empty() {
            return 0.0;
        }
        let target = at.as_secs_f64();
        let mut start = state
            .segments
            .partition_point(|(s, _)| *s <= target)
            .saturating_sub(1)
            .min(state.segments.len() - 1);
        if !self.is_live() && state.segments[start].0 > target && start > 0 {
            start -= 1;
        }
        let mut idx = start;
        while idx < state.segments.len() && state.ready.contains_key(&idx) {
            idx += 1;
        }
        if idx == start {
            return 0.0;
        }
        if state.ended && idx == state.segments.len() {
            return f64::INFINITY;
        }
        let end_time = state.segments.get(idx).map_or_else(
            || state.segments.last().map_or(target, |(s, _)| *s + 4.0),
            |(s, _)| *s,
        );
        (end_time - target).max(0.0)
    }

    pub(crate) fn segment_for(&self, at: Duration) -> usize {
        if self.is_live() {
            return 0;
        }
        let state = self.owner.0.state.lock().unwrap();
        let target = at.as_secs_f64();
        let idx = state
            .segments
            .partition_point(|(start, _)| *start <= target);
        idx.saturating_sub(1)
            .min(state.segments.len().saturating_sub(1))
    }

    pub(crate) fn open_decoder(&self, at: Duration) -> Result<HlsPcmSource, String> {
        if self.is_live() && !at.is_zero() {
            return Err("no se admite saltar en una transmisión en vivo".into());
        }
        let mut start_seg = self.segment_for(at);
        let (start_seg, seg_start) = {
            let mut state = self.owner.0.state.lock().unwrap();
            if state.cancelled {
                return Err("stream HLS cancelado".into());
            }
            let target = at.as_secs_f64();
            let mut s = state.segments.get(start_seg).map_or(0.0, |(s, _)| *s);
            // Match aeri's hls.rs: rounded #EXTINF durations can place start_seg just after `at`.
            if !self.is_live() && s > target && start_seg > 0 {
                start_seg -= 1;
                s = state.segments.get(start_seg).map_or(0.0, |(s, _)| *s);
            }
            state.cursor = start_seg;
            self.owner.0.work.notify_waiters();
            (start_seg, s)
        };
        let first_bytes = wait_segment(&self.owner.0, start_seg)
            .ok_or_else(|| "no se pudo descargar el primer segmento HLS".to_owned())?;
        let (channels, sample_rate, decoder, samples) = decode_first_segment(&first_bytes)?;
        // Trim samples inside the starting segment so seeks land near `at`.
        let skip_secs = if self.is_live() {
            0.0
        } else {
            (at.as_secs_f64() - seg_start).max(0.0)
        };
        let skip_samples = ((skip_secs * f64::from(sample_rate.get())).round() as usize)
            .saturating_mul(usize::from(channels.get()));
        let offset = skip_samples.min(samples.len());
        if samples.is_empty() {
            return Err("el segmento HLS no contiene muestras AAC".into());
        }
        Ok(HlsPcmSource {
            shared: Arc::clone(&self.owner.0),
            next_seg: start_seg + 1,
            decoder,
            samples,
            offset,
            channels,
            sample_rate,
            duration: self.owner.0.duration,
        })
    }

    /// Opens an in-memory decoder that reads strictly ready segments without triggering
    /// waits or shifting the shared playback cursor (used by `improve_align`).
    pub(crate) fn open_decoder_in_memory(
        &self,
        at: Duration,
    ) -> Result<HlsInMemoryPcmSource, String> {
        if self.is_live() && !at.is_zero() {
            return Err("no se admite alinear una transmisión en vivo".into());
        }
        let mut start_seg = self.segment_for(at);
        let (first_bytes, start_seg, seg_start) = {
            let state = self.owner.0.state.lock().unwrap();
            if state.cancelled {
                return Err("stream HLS cancelado".into());
            }
            let target = at.as_secs_f64();
            let mut s = state.segments.get(start_seg).map_or(0.0, |(s, _)| *s);
            if !self.is_live() && s > target && start_seg > 0 {
                start_seg -= 1;
                s = state.segments.get(start_seg).map_or(0.0, |(s, _)| *s);
            }
            let bytes = state
                .ready
                .get(&start_seg)
                .cloned()
                .ok_or_else(|| "segmento inicial HLS no disponible en memoria".to_owned())?;
            (bytes, start_seg, s)
        };
        let (channels, sample_rate, decoder, samples) = decode_first_segment(&first_bytes)?;
        let skip_secs = if self.is_live() {
            0.0
        } else {
            (at.as_secs_f64() - seg_start).max(0.0)
        };
        let skip_samples = ((skip_secs * f64::from(sample_rate.get())).round() as usize)
            .saturating_mul(usize::from(channels.get()));
        let offset = skip_samples.min(samples.len());
        if samples.is_empty() {
            return Err("el segmento HLS no contiene muestras AAC".into());
        }
        Ok(HlsInMemoryPcmSource {
            shared: Arc::clone(&self.owner.0),
            next_seg: start_seg + 1,
            decoder,
            samples,
            offset,
            channels,
            sample_rate,
            duration: self.owner.0.duration,
        })
    }
}

/// Non-blocking HLS decoder reading solely segments already present in memory.
pub(crate) struct HlsInMemoryPcmSource {
    shared: Arc<HlsShared>,
    next_seg: usize,
    decoder: AacDecoder,
    samples: Vec<Sample>,
    offset: usize,
    channels: ChannelCount,
    sample_rate: SampleRate,
    duration: Option<Duration>,
}

impl Iterator for HlsInMemoryPcmSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        while self.offset >= self.samples.len() {
            let idx = self.next_seg;
            let bytes = {
                let state = self.shared.state.lock().unwrap();
                state.ready.get(&idx).cloned()?
            };
            self.next_seg += 1;
            self.samples.clear();
            self.offset = 0;
            if bytes.is_empty() {
                continue;
            }
            decode_segment_into(&bytes, &mut self.decoder, &mut self.samples).ok()?;
        }
        let sample = self.samples[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for HlsInMemoryPcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

pub(crate) struct HlsPcmSource {
    shared: Arc<HlsShared>,
    next_seg: usize,
    decoder: AacDecoder,
    samples: Vec<Sample>,
    offset: usize,
    channels: ChannelCount,
    sample_rate: SampleRate,
    duration: Option<Duration>,
}

impl Iterator for HlsPcmSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        while self.offset >= self.samples.len() {
            let idx = self.next_seg;
            {
                let state = self.shared.state.lock().unwrap();
                if state.ended && idx >= state.segments.len() {
                    return None;
                }
            }
            let bytes = wait_segment(&self.shared, idx)?;
            self.next_seg += 1;
            self.samples.clear();
            self.offset = 0;
            if bytes.is_empty() {
                continue;
            }
            if let Err(err) = decode_segment_into(&bytes, &mut self.decoder, &mut self.samples) {
                crate::android_diag(&format!("hls decode err seg={idx} err={err}"));
                self.shared.failed.store(true, Ordering::Release);
                return None;
            }
        }
        let sample = self.samples[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for HlsPcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

fn wait_segment(shared: &HlsShared, idx: usize) -> Option<Vec<u8>> {
    let mut state = shared.state.lock().unwrap();
    state.cursor = state.cursor.min(idx);
    shared.work.notify_waiters();
    loop {
        if state.cancelled {
            return None;
        }
        if let Some(bytes) = state.ready.get(&idx).cloned() {
            state.cursor = idx + 1;
            shared.work.notify_waiters();
            return Some(bytes);
        }
        if state.ended && idx >= state.segments.len() {
            return None;
        }
        if state.failed {
            return None;
        }
        let (guard, timeout) = shared.available.wait_timeout(state, WAIT_TIMEOUT).unwrap();
        state = guard;
        if timeout.timed_out() && !state.ready.contains_key(&idx) {
            if state.ended && idx >= state.segments.len() {
                return None;
            }
            state.failed = true;
            shared.failed.store(true, Ordering::Release);
            shared.available.notify_all();
            crate::android_diag(&format!("hls wait timeout seg={idx}"));
            return None;
        }
    }
}

async fn run_hls_workers(
    shared: Arc<HlsShared>,
    client: Client,
    refresher: Option<HlsRefresher>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
) {
    let mut set = JoinSet::new();
    for _ in 0..WORKERS {
        let shared = Arc::clone(&shared);
        let client = client.clone();
        let refresher = refresher.clone();
        let refresh_lock = Arc::clone(&refresh_lock);
        set.spawn(async move {
            worker_loop(shared, client, refresher, refresh_lock).await;
        });
    }
    while set.join_next().await.is_some() {}
}

async fn worker_loop(
    shared: Arc<HlsShared>,
    client: Client,
    refresher: Option<HlsRefresher>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
) {
    loop {
        let next = {
            let mut state = shared.state.lock().unwrap();
            if state.cancelled || state.failed {
                return;
            }
            let ahead = if state.head_only {
                HEAD_SEGMENTS
            } else {
                AHEAD_SEGMENTS
            };
            let end = (state.cursor + ahead).min(state.segments.len());
            let wanted = (state.cursor..end)
                .find(|idx| !state.ready.contains_key(idx) && !state.in_flight.contains(idx));
            if let Some(idx) = wanted {
                state.in_flight.insert(idx);
                Some((idx, state.segments[idx].1.clone(), state.url_generation))
            } else {
                None
            }
        };
        let Some((idx, mut url, mut generation)) = next else {
            shared.work.notified().await;
            continue;
        };

        let mut refreshes = 0usize;
        let result = loop {
            let fetched = fetch_segment(&client, url.clone()).await;
            match fetched {
                Ok(raw) => {
                    if shared.transport_stream && !raw.is_empty() {
                        break unpack_mpegts_audio(&raw);
                    }
                    break Ok(raw);
                }
                Err((err, forbidden)) if forbidden && refreshes < MAX_URL_REFRESHES => {
                    let Some(ref refresh_fn) = refresher else {
                        break Err(err);
                    };
                    refreshes += 1;
                    let renewed = {
                        let _guard = refresh_lock.lock().await;
                        let already = {
                            let state = shared.state.lock().unwrap();
                            (state.url_generation != generation)
                                .then(|| state.segments.get(idx).map(|(_, u)| u.clone()))
                                .flatten()
                        };
                        if let Some(new_url) = already {
                            let new_gen = shared.state.lock().unwrap().url_generation;
                            Some((new_url, new_gen))
                        } else if let Some(new_segments) = refresh_fn().await
                            && idx < new_segments.len()
                        {
                            crate::android_diag(&format!(
                                "hls refreshed playlist seg={idx} count={}",
                                new_segments.len()
                            ));
                            let mut state = shared.state.lock().unwrap();
                            let next_url = new_segments[idx].1.clone();
                            state.segments = new_segments;
                            state.url_generation = state.url_generation.wrapping_add(1);
                            Some((next_url, state.url_generation))
                        } else {
                            None
                        }
                    };
                    if let Some((new_url, new_gen)) = renewed {
                        url = new_url;
                        generation = new_gen;
                        continue;
                    }
                    break Err(err);
                }
                Err((err, _)) => break Err(err),
            }
        };

        let mut state = shared.state.lock().unwrap();
        state.in_flight.remove(&idx);
        if state.cancelled {
            return;
        }
        match result {
            Ok(bytes) => {
                state.ready.insert(idx, bytes);
                while state.ready.len() > MAX_READY_SEGMENTS {
                    let cursor = state.cursor;
                    let Some(evict) = state
                        .ready
                        .keys()
                        .copied()
                        .max_by_key(|k| k.abs_diff(cursor))
                    else {
                        break;
                    };
                    if evict == idx {
                        break;
                    }
                    state.ready.remove(&evict);
                }
            }
            Err(err) => {
                crate::android_diag(&format!("hls segment failed seg={idx} err={err}"));
                state.failed = true;
                shared.failed.store(true, Ordering::Release);
            }
        }
        shared.available.notify_all();
        shared.work.notify_waiters();
    }
}

async fn run_live_poller(shared: Arc<HlsShared>, client: Client, mut live: HlsLiveConfig) {
    let interval = live
        .target_duration
        .clamp(Duration::from_secs(1), Duration::from_secs(10));
    let mut failures = 0usize;
    let mut refreshes = 0usize;
    loop {
        tokio::time::sleep(interval / 2).await;
        if {
            let state = shared.state.lock().unwrap();
            state.cancelled || state.failed || state.ended
        } {
            return;
        }
        match fetch_text_with_timeout(&client, live.media_url.clone()).await {
            Ok(text) => {
                failures = 0;
                refreshes = 0;
                let parsed = parse_media_playlist(&text);
                let mut state = shared.state.lock().unwrap();
                if state.cancelled {
                    return;
                }
                let base_seq = parsed.media_sequence;
                let mut added = 0usize;
                for (offset, seg) in parsed.segments.into_iter().enumerate() {
                    let seq = base_seq.saturating_add(offset as u64);
                    if seq >= state.live_next_seq {
                        state.segments.push(seg);
                        state.live_next_seq = seq.saturating_add(1);
                        added += 1;
                    }
                }
                if parsed.ended {
                    state.ended = true;
                }
                if !live.transport_stream && parsed.transport_stream {
                    crate::android_diag("hls live playlist unexpectedly reported .ts segments");
                }
                if added > 0 || parsed.ended {
                    shared.available.notify_all();
                    shared.work.notify_waiters();
                }
                if state.ended {
                    return;
                }
            }
            Err(err) => {
                let expired = err.starts_with("HTTP 401")
                    || err.starts_with("HTTP 403")
                    || err.starts_with("HTTP 404")
                    || err.starts_with("HTTP 410");
                if expired
                    && refreshes < MAX_URL_REFRESHES
                    && let Some(ref refresh_fn) = live.refresher
                    && let Some(fresh_url) = refresh_fn().await
                {
                    refreshes += 1;
                    failures = 0;
                    live.media_url = fresh_url;
                    crate::android_diag("hls live playlist refreshed");
                    continue;
                }
                failures += 1;
                crate::android_diag(&format!("hls live poll err ({failures}): {err}"));
                if failures >= MAX_LIVE_POLL_FAILURES {
                    let mut state = shared.state.lock().unwrap();
                    state.failed = true;
                    shared.failed.store(true, Ordering::Release);
                    shared.available.notify_all();
                    shared.work.notify_waiters();
                    return;
                }
            }
        }
    }
}

pub(crate) fn parse_media_playlist(media: &str) -> ParsedHlsPlaylist {
    let mut segments = Vec::new();
    let mut at = 0.0_f64;
    let mut dur = 0.0_f64;
    let mut media_sequence = 0_u64;
    let mut target_duration_secs = 2.0_f64;
    let mut transport_stream = false;
    let mut ended = false;
    for line in media.lines().map(str::trim) {
        if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = val.trim().parse::<u64>() {
                media_sequence = seq;
            }
        } else if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(td) = val.trim().parse::<f64>()
                && td.is_finite()
                && td > 0.0
            {
                target_duration_secs = td;
            }
        } else if let Some(val) = line.strip_prefix("#EXTINF:") {
            dur = val
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|d| d.is_finite() && *d >= 0.0)
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Ok(url) = Url::parse(line)
                && url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
            {
                if url.path().to_ascii_lowercase().ends_with(".ts") {
                    transport_stream = true;
                }
                segments.push((at, url));
            }
            at += dur;
            dur = 0.0;
        }
    }
    ParsedHlsPlaylist {
        segments,
        total_secs: at,
        media_sequence,
        target_duration_secs,
        transport_stream,
        ended,
    }
}

/// Strictly validates and parses a finished Safari HLS media playlist (matching `aeri`'s
/// `hls::safari_playlist`): requires `#EXT-X-ENDLIST`, rejects `#EXT-X-MAP`,
/// `#EXT-X-BYTERANGE`, and encrypted `#EXT-X-KEY` (anything other than `METHOD=NONE`),
/// resolves relative segment URLs against `base`, and enforces strict `#EXTINF` pairing.
pub(crate) fn parse_safari_media_playlist(
    base: &Url,
    text: &str,
) -> Result<SafariPlaylist, String> {
    if !text.lines().any(|line| line.trim() == "#EXT-X-ENDLIST") {
        return Err("Safari devolvió una playlist HLS sin finalizar (#EXT-X-ENDLIST)".into());
    }
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MAP:")
            || line.starts_with("#EXT-X-BYTERANGE:")
            || line
                .strip_prefix("#EXT-X-KEY:")
                .is_some_and(|key| key.trim() != "METHOD=NONE")
        {
            return Err("playlist HLS de Safari con etiquetas no soportadas".into());
        }
    }
    let mut segments = Vec::new();
    let mut duration_secs = 0.0_f64;
    let mut pending: Option<f64> = None;
    for line in text.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            if pending.is_some() {
                return Err("duración #EXTINF sin segmento en playlist HLS".into());
            }
            let seconds = value
                .split(',')
                .next()
                .unwrap_or_default()
                .trim()
                .parse::<f64>()
                .map_err(|_| "duración #EXTINF inválida en playlist HLS".to_owned())?;
            if !seconds.is_finite() || seconds < 0.0 {
                return Err("duración #EXTINF inválida en playlist HLS".into());
            }
            pending = Some(seconds);
        } else if !line.is_empty() && !line.starts_with('#') {
            let seconds = pending
                .take()
                .ok_or_else(|| "segmento HLS sin duración #EXTINF".to_owned())?;
            let url = base
                .join(line)
                .map_err(|_| "URL de segmento HLS inválida".to_owned())?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("URL de segmento HLS no permitida".into());
            }
            segments.push((duration_secs, url));
            duration_secs += seconds;
        }
    }
    if pending.is_some() {
        return Err("duración #EXTINF sin segmento en playlist HLS".into());
    }
    if !duration_secs.is_finite() || duration_secs <= 0.0 || segments.is_empty() {
        return Err("playlist HLS de Safari vacía".into());
    }
    let duration = Duration::from_secs_f64(duration_secs);
    Ok(SafariPlaylist { segments, duration })
}

/// Fetches and validates a finished Safari HLS media playlist.
#[allow(dead_code)]
pub(crate) async fn fetch_safari_playlist(
    client: &Client,
    url: &Url,
    user_agent: &str,
) -> Result<(Vec<(f64, Url)>, Duration), String> {
    let mut resp = tokio::time::timeout(
        STALL_TIMEOUT,
        client
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, user_agent)
            .send(),
    )
    .await
    .map_err(|_| "timeout".to_owned())?
    .map_err(|e| e.without_url().to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let base = resp.url().clone();
    let mut out = Vec::new();
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, resp.chunk())
        .await
        .map_err(|_| "stall".to_owned())?
        .map_err(|e| e.without_url().to_string())?
    {
        if out.len().saturating_add(chunk.len()) > MAX_SEGMENT_BYTES {
            return Err("playlist HLS demasiado grande".into());
        }
        out.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(out).map_err(|_| "playlist HLS no UTF-8".to_owned())?;
    let playlist = parse_safari_media_playlist(&base, &text)?;
    Ok((playlist.segments, playlist.duration))
}

async fn fetch_text_with_timeout(client: &Client, url: Url) -> Result<String, String> {
    let mut resp = tokio::time::timeout(STALL_TIMEOUT, client.get(url).send())
        .await
        .map_err(|_| "timeout".to_owned())?
        .map_err(|e| e.without_url().to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, resp.chunk())
        .await
        .map_err(|_| "stall".to_owned())?
        .map_err(|e| e.without_url().to_string())?
    {
        if out.len().saturating_add(chunk.len()) > MAX_SEGMENT_BYTES {
            return Err("playlist HLS demasiado grande".into());
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).map_err(|_| "playlist HLS no UTF-8".into())
}

async fn fetch_segment(client: &Client, url: Url) -> Result<Vec<u8>, (String, bool)> {
    let mut current = url;
    let mut tried_alt = false;
    let mut last_err = (String::from("sin respuesta"), false);
    for attempt in 0..FETCH_ATTEMPTS {
        match fetch_segment_once(client, current.clone()).await {
            Ok(bytes) => return Ok(bytes),
            Err((err, forbidden)) => {
                if forbidden {
                    return Err((err, true));
                }
                last_err = (err, false);
                if !tried_alt && let Some(alt) = crate::native_range::second_host(&current) {
                    tried_alt = true;
                    current = alt;
                }
                if attempt + 1 < FETCH_ATTEMPTS {
                    tokio::time::sleep(RETRY_DELAY.saturating_mul((attempt + 1) as u32)).await;
                }
            }
        }
    }
    Err(last_err)
}

async fn fetch_segment_once(client: &Client, mut url: Url) -> Result<Vec<u8>, (String, bool)> {
    let mut hops = 0usize;
    let mut response = loop {
        let resp = tokio::time::timeout(STALL_TIMEOUT, client.get(url.clone()).send())
            .await
            .map_err(|_| ("send stall".to_owned(), false))?
            .map_err(|e| (format!("send: {}", e.without_url()), false))?;
        if resp.status().is_redirection() && hops < MAX_REDIRECTS {
            let Some(next) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .filter(|next| {
                    next.scheme() == "https"
                        && next
                            .host_str()
                            .is_some_and(|h| h.ends_with(".googlevideo.com"))
                })
            else {
                return Err(("redirección HLS no permitida".into(), false));
            };
            url = next;
            hops += 1;
            continue;
        }
        break resp;
    };
    let status = response.status();
    if status != StatusCode::OK {
        let expired = matches!(
            status,
            StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::GONE
        );
        return Err((format!("HTTP {status}"), expired));
    }
    let mut out = Vec::new();
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
        .await
        .map_err(|_| ("chunk stall".to_owned(), false))?
        .map_err(|e| (format!("chunk: {}", e.without_url()), false))?
    {
        if out.len().saturating_add(chunk.len()) > MAX_SEGMENT_BYTES {
            return Err(("segmento HLS demasiado grande".into(), false));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

mpeg2ts_reader::packet_filter_switch! {
    AudioTsFilter<AudioTsContext> {
        Pat: PatPacketFilter<AudioTsContext>,
        Pmt: PmtPacketFilter<AudioTsContext>,
        Audio: PesPacketFilter<AudioTsContext, AudioTsConsumer>,
        Ignore: NullPacketFilter<AudioTsContext>,
    }
}

#[derive(Default)]
pub struct AudioTsContext {
    changes: FilterChangeset<AudioTsFilter>,
    audio_pid: Option<Pid>,
    audio: Vec<u8>,
    damaged: bool,
}

impl demultiplex::DemuxContext for AudioTsContext {
    type F = AudioTsFilter;

    fn filter_changeset(&mut self) -> &mut FilterChangeset<AudioTsFilter> {
        &mut self.changes
    }

    fn construct(&mut self, request: FilterRequest<'_, '_>) -> AudioTsFilter {
        match request {
            FilterRequest::ByPid(Pid::PAT) => AudioTsFilter::Pat(PatPacketFilter::default()),
            FilterRequest::Pmt {
                pid,
                program_number,
            } => AudioTsFilter::Pmt(PmtPacketFilter::new(pid, program_number)),
            FilterRequest::ByStream {
                stream_type: StreamType::ADTS,
                stream_info,
                ..
            } if *self.audio_pid.get_or_insert(stream_info.elementary_pid())
                == stream_info.elementary_pid() =>
            {
                AudioTsFilter::Audio(PesPacketFilter::new(AudioTsConsumer))
            }
            _ => AudioTsFilter::Ignore(NullPacketFilter::default()),
        }
    }
}

pub struct AudioTsConsumer;

impl ElementaryStreamConsumer<AudioTsContext> for AudioTsConsumer {
    fn start_stream(&mut self, _: &mut AudioTsContext) {}

    fn begin_packet(&mut self, ctx: &mut AudioTsContext, header: PesHeader<'_>) {
        match header.contents() {
            PesContents::Parsed(Some(packet)) => ctx.audio.extend_from_slice(packet.payload()),
            _ => ctx.damaged = true,
        }
    }

    fn continue_packet(&mut self, ctx: &mut AudioTsContext, data: &[u8]) {
        ctx.audio.extend_from_slice(data);
    }

    fn end_packet(&mut self, _: &mut AudioTsContext) {}

    fn continuity_error(&mut self, ctx: &mut AudioTsContext) {
        ctx.damaged = true;
    }
}

/// Extracts elementary ADTS AAC frames from a muxed MPEG-TS HLS segment.
pub(crate) fn unpack_mpegts_audio(segment: &[u8]) -> Result<Vec<u8>, String> {
    if segment.is_empty()
        || segment.len() % TsPacket::SIZE != 0
        || !segment.chunks_exact(TsPacket::SIZE).all(|p| p[0] == 0x47)
    {
        return Err("segmento MPEG-TS inválido".into());
    }
    let mut ctx = AudioTsContext::default();
    Demultiplex::new(&mut ctx).push(&mut ctx, segment);
    if ctx.damaged {
        return Err("pista de audio MPEG-TS dañada".into());
    }
    if ctx.audio.is_empty() {
        return Err("sin audio AAC en segmento MPEG-TS".into());
    }
    Ok(ctx.audio)
}

/// Skips an optional leading ID3v2 tag (Apple's packed-audio timestamp header).
fn skip_id3(data: &[u8]) -> &[u8] {
    let mut rest = data;
    while rest.len() >= 10 && &rest[0..3] == b"ID3" {
        let size = ((usize::from(rest[6] & 0x7f)) << 21)
            | ((usize::from(rest[7] & 0x7f)) << 14)
            | ((usize::from(rest[8] & 0x7f)) << 7)
            | usize::from(rest[9] & 0x7f);
        let footer = if rest[5] & 0x10 != 0 { 10 } else { 0 };
        let total = 10 + size + footer;
        if total > rest.len() {
            break;
        }
        rest = &rest[total..];
    }
    rest
}

struct AdtsFrame<'a> {
    payload: &'a [u8],
    rate: u32,
    channels: u16,
    next: usize,
}

fn next_adts(data: &[u8], off: usize) -> Option<AdtsFrame<'_>> {
    let h = data.get(off..off + 7)?;
    if h[0] != 0xff || (h[1] & 0xf6) != 0xf0 {
        return None;
    }
    let header_len = if (h[1] & 1) == 1 { 7 } else { 9 };
    let rate = *RATES.get(((h[2] >> 2) & 0x0f) as usize)?;
    let channels = u16::from(((h[2] & 1) << 2) | (h[3] >> 6));
    let frame_len =
        (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | (usize::from(h[5]) >> 5);
    if frame_len < header_len || off + frame_len > data.len() || (h[6] & 3) != 0 {
        return None;
    }
    Some(AdtsFrame {
        payload: &data[off + header_len..off + frame_len],
        rate,
        channels,
        next: off + frame_len,
    })
}

fn make_aac_decoder(rate: u32, channels: u16) -> Result<AacDecoder, String> {
    let rate_idx = RATES
        .iter()
        .position(|&r| r == rate)
        .ok_or("frecuencia AAC no soportada")? as u8;
    // 2-byte AudioSpecificConfig: AAC-LC (object type 2).
    let asc = [
        (2u8 << 3) | (rate_idx >> 1),
        ((rate_idx & 1) << 7) | ((channels as u8) << 3),
    ];
    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_AAC)
        .with_sample_rate(rate)
        .with_extra_data(asc.into());
    AacDecoder::try_new(&params, &DecoderOptions::default()).map_err(|e| e.to_string())
}

fn decode_first_segment(
    data: &[u8],
) -> Result<(ChannelCount, SampleRate, AacDecoder, Vec<Sample>), String> {
    let body = skip_id3(data);
    let mut off = 0;
    let first = loop {
        if off >= body.len() {
            return Err("no se encontró cabecera ADTS válida".into());
        }
        if let Some(frame) = next_adts(body, off) {
            break frame;
        }
        off += 1;
    };
    let channels =
        ChannelCount::new(first.channels.max(1)).ok_or("número de canales AAC inválido")?;
    let rate = SampleRate::new(first.rate).ok_or("frecuencia AAC inválida")?;
    let mut decoder = make_aac_decoder(first.rate, first.channels.max(1))?;
    let mut samples = Vec::new();
    decode_segment_into(&body[off..], &mut decoder, &mut samples)?;
    Ok((channels, rate, decoder, samples))
}

fn decode_segment_into(
    data: &[u8],
    decoder: &mut AacDecoder,
    out: &mut Vec<Sample>,
) -> Result<(), String> {
    let body = skip_id3(data);
    let mut off = 0usize;
    let mut ts = 0u64;
    let mut buf: Option<SampleBuffer<Sample>> = None;
    while off < body.len() {
        let Some(frame) = next_adts(body, off) else {
            off += 1;
            continue;
        };
        let packet = Packet::new_from_slice(0, ts, 1024, frame.payload);
        off = frame.next;
        ts += 1024;
        if let Ok(decoded) = decoder.decode(&packet)
            && decoded.frames() > 0
        {
            let spec = *decoded.spec();
            let target =
                buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
            if target.capacity() < decoded.capacity() {
                *target = SampleBuffer::new(decoded.capacity() as u64, spec);
            }
            target.copy_interleaved_ref(decoded);
            out.extend_from_slice(target.samples());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_id3_header_and_parses_synchsafe_length() {
        let mut data = vec![b'I', b'D', b'3', 4, 0, 0, 0, 0, 0, 4, 1, 2, 3, 4];
        data.extend_from_slice(&[0xff, 0xf1, 0x50, 0x80]);
        assert_eq!(skip_id3(&data), &[0xff, 0xf1, 0x50, 0x80]);
    }

    #[test]
    fn parses_valid_adts_frame_header() {
        // AAC-LC, 44100 Hz (idx 4), stereo (2 ch), frame_len = 10 bytes (7 header + 3 payload)
        let frame = [0xff, 0xf1, 0x50, 0x80, 0x01, 0x5f, 0xfc, 0xaa, 0xbb, 0xcc];
        let parsed = next_adts(&frame, 0).expect("valid ADTS header");
        assert_eq!(parsed.rate, 44_100);
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.payload, &[0xaa, 0xbb, 0xcc]);
        assert_eq!(parsed.next, 10);
    }

    #[test]
    fn parses_live_media_playlist_sequence_and_target_duration() {
        let text = "\
#EXTM3U
#EXT-X-TARGETDURATION:5
#EXT-X-MEDIA-SEQUENCE:42
#EXTINF:5.0,
https://rr1.googlevideo.com/seg42
#EXTINF:5.0,
https://rr1.googlevideo.com/seg43
";
        let parsed = parse_media_playlist(text);
        assert!(!parsed.ended);
        assert_eq!(parsed.media_sequence, 42);
        assert_eq!(parsed.target_duration_secs, 5.0);
        assert_eq!(parsed.segments.len(), 2);
    }

    #[test]
    fn rejects_invalid_mpegts_segments() {
        assert!(unpack_mpegts_audio(&[]).is_err());
        assert!(unpack_mpegts_audio(&[0x00; 188]).is_err());
        assert!(unpack_mpegts_audio(&[0x47; 100]).is_err());
    }

    #[test]
    fn detects_transport_stream_in_live_playlist() {
        let text = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXTINF:4.0,
https://rr1.googlevideo.com/live/seg7.ts?sq=7
";
        let parsed = parse_media_playlist(text);
        assert!(!parsed.ended);
        assert!(parsed.transport_stream);
        assert_eq!(parsed.media_sequence, 7);
    }

    #[test]
    fn validates_safari_playlist_rules_strictly() {
        let base = Url::parse("https://manifest.googlevideo.com/api/manifest/index.m3u8").unwrap();
        let valid = "\
#EXTM3U
#EXT-X-TARGETDURATION:5
#EXT-X-KEY:METHOD=NONE
#EXTINF:5.0,
seg0.ts
#EXTINF:4.5,
https://rr1.googlevideo.com/seg1.ts
#EXT-X-ENDLIST
";
        let parsed = parse_safari_media_playlist(&base, valid).expect("valid Safari playlist");
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(
            parsed.segments[0].1.as_str(),
            "https://manifest.googlevideo.com/api/manifest/seg0.ts"
        );
        assert_eq!(parsed.duration, Duration::from_secs_f64(9.5));

        let unfinished = "#EXTM3U\n#EXTINF:5.0,\nseg0.ts\n";
        assert!(parse_safari_media_playlist(&base, unfinished).is_err());

        let with_map =
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_safari_media_playlist(&base, with_map).is_err());

        let with_byterange =
            "#EXTM3U\n#EXT-X-BYTERANGE:100@0\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_safari_media_playlist(&base, with_byterange).is_err());

        let encrypted =
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_safari_media_playlist(&base, encrypted).is_err());

        let orphan = "#EXTM3U\n#EXTINF:5.0,\n#EXT-X-ENDLIST\n";
        assert!(parse_safari_media_playlist(&base, orphan).is_err());
    }
}
