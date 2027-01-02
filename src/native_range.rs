//! Seekable, read-ahead access to a bounded HTTP media resource.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use reqwest::{Client, StatusCode, Url};
use tokio::sync::Notify;
use tokio::task::JoinSet;

mod segment_index;
use segment_index::SegmentIndex;

const FIRST_BLOCK: usize = 64 * 1024;
// Readers receive a complete range at once. Bound the wait for an uncached seek on mobile.
const BLOCK: usize = if cfg!(target_os = "android") {
    96 * 1024
} else {
    256 * 1024
};
const WORKERS: usize = 4;
const READ_AHEAD: usize = 3;
const ANDROID_READ_AHEAD: usize = 6;
const ANDROID_CACHE_BLOCKS: usize = 12 * 1024 * 1024 / BLOCK;
const DESKTOP_WINDOWED_FROM: usize = 40 * 1024 * 1024;
const DESKTOP_CACHE_BLOCKS: usize = 48; // 40 ahead + 8 behind (12 MiB window at 256 KiB).
const RANGE_FETCH_ATTEMPTS: usize = if cfg!(target_os = "android") { 4 } else { 6 };
const RANGE_RETRY_BASE: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_millis(400)
};
const HEAD_BLOCKS: usize = 2;
/// Maximum blocks beyond `HEAD_BLOCKS` that a prefetch peek (`warm_at`) may request.
const PEEK_BLOCKS: usize = 3;
const STALL_TIMEOUT: Duration = if cfg!(target_os = "android") {
    Duration::from_secs(10)
} else {
    Duration::from_secs(20)
};
const MAX_URL_REFRESHES: usize = 2;
const MAX_REDIRECTS: usize = 2;
const RANGE_READ_WAIT_TIMEOUT: Duration = if cfg!(target_os = "android") {
    Duration::from_secs(15)
} else {
    Duration::from_secs(30)
};

pub(crate) type UrlRefresher = Arc<
    dyn Fn(io::ErrorKind) -> std::pin::Pin<Box<dyn Future<Output = Option<Url>> + Send>>
        + Send
        + Sync,
>;

/// Owning handle. Readers cannot keep a cancelled source or its requests alive.
#[derive(Clone)]
pub(crate) struct RangeSource {
    owner: Arc<Owner>,
    format: Option<(crate::native_source::AudioCodec, Option<u32>)>,
    loudness_db: Option<f32>,
}

struct Owner(Arc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl RangeSource {
    pub(crate) fn new(client: Client, url: Url, length: usize) -> Self {
        Self::with_duration(client, url, length, None)
    }

    pub(crate) fn with_duration(
        client: Client,
        url: Url,
        length: usize,
        duration: Option<Duration>,
    ) -> Self {
        Self::with_duration_and_refresher(client, url, length, duration, None)
    }

    pub(crate) fn with_duration_and_refresher(
        client: Client,
        url: Url,
        length: usize,
        duration: Option<Duration>,
        refresher: Option<UrlRefresher>,
    ) -> Self {
        let blocks = usize::from(length > 0) + length.saturating_sub(FIRST_BLOCK).div_ceil(BLOCK);
        let shared = Arc::new(Shared {
            length,
            duration,
            refused: AtomicBool::new(false),
            state: Mutex::new(State {
                cancelled: false,
                blocks: (0..blocks).map(|_| BlockState::Missing).collect(),
                demand: VecDeque::new(),
                frontier: 0,
                segment_index: None,
                seek_hint: None,
                next_reader: 0,
                ready_order: VecDeque::new(),
                cache_limit: if cfg!(target_os = "android") {
                    Some(ANDROID_CACHE_BLOCKS)
                } else if length > DESKTOP_WINDOWED_FROM {
                    Some(DESKTOP_CACHE_BLOCKS)
                } else {
                    None
                },
                evicted: false,
                cache_target: None,
                head_only: false,
                peeked: Vec::new(),
                yield_to: None,
            }),
            available: Condvar::new(),
            work: Notify::new(),
        });
        // Also wake blocking readers if the async runtime shuts down unexpectedly.
        let worker = Owner(Arc::clone(&shared));
        tokio::spawn(async move { run_worker(&worker, client, url, refresher).await });
        Self {
            owner: Arc::new(Owner(shared)),
            format: None,
            loudness_db: None,
        }
    }

    pub(crate) fn with_audio_format(
        mut self,
        codec: crate::native_source::AudioCodec,
        bitrate: Option<u32>,
    ) -> Self {
        self.format = Some((codec, bitrate));
        self
    }

    pub(crate) fn with_loudness_db(mut self, loudness_db: Option<f32>) -> Self {
        self.loudness_db = loudness_db;
        self
    }

    /// Attaches an optional persistent disk cache target. When every block completes
    /// without eviction or cancellation, the full stream is written atomically.
    pub(crate) fn with_cache_target(
        self,
        epoch: u64,
        header: crate::audio_cache::AudioCacheHeader,
    ) -> Self {
        let mut state = self.owner.0.state.lock().unwrap();
        state.cache_target = Some((epoch, header));
        drop(state);
        self
    }

    pub(crate) fn loudness_db(&self) -> Option<f32> {
        self.loudness_db
    }

    pub(crate) fn audio_format(&self) -> (Option<crate::native_source::AudioCodec>, Option<u32>) {
        self.format
            .map_or((None, None), |(codec, bitrate)| (Some(codec), bitrate))
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.owner.0.duration
    }

    pub(crate) fn reader(&self) -> RangeReader {
        let id = {
            let mut state = self.owner.0.state.lock().unwrap();
            let id = state.next_reader;
            state.next_reader += 1;
            id
        };
        RangeReader {
            shared: Arc::clone(&self.owner.0),
            failed: Arc::default(),
            cancelled: Arc::new(ReaderCancellation {
                id,
                stopped: AtomicBool::default(),
                changed: Notify::new(),
            }),
            position: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.owner.0.length
    }

    pub(crate) fn cancel(&self) {
        self.owner.0.cancel();
    }

    pub(crate) fn is_refused(&self) -> bool {
        self.owner.0.refused.load(Ordering::Acquire)
    }

    pub(crate) fn is_evicted(&self) -> bool {
        self.owner.0.state.lock().unwrap().evicted
    }

    /// Returns a non-blocking reader that serves only blocks already cached in memory,
    /// returning `ErrorKind::WouldBlock` instead of issuing network requests.
    pub(crate) fn in_memory_reader(&self) -> InMemoryRangeReader {
        InMemoryRangeReader {
            shared: Arc::clone(&self.owner.0),
            position: 0,
        }
    }

    /// Returns a peeking reader bounded by `PEEK_BLOCKS` beyond `HEAD_BLOCKS` while
    /// `head_only` is active. Holds `Owner` so an in-flight peek finishes cleanly before
    /// tearing down the buffer.
    pub(crate) fn peek_reader(&self) -> PeekReader {
        let id = {
            let mut state = self.owner.0.state.lock().unwrap();
            let id = state.next_reader;
            state.next_reader += 1;
            id
        };
        PeekReader {
            _owner: Arc::clone(&self.owner),
            shared: Arc::clone(&self.owner.0),
            cancelled: Arc::new(ReaderCancellation {
                id,
                stopped: AtomicBool::default(),
                changed: Notify::new(),
            }),
            position: 0,
        }
    }

    /// Warms the target timestamp's byte range inside a prefetched source without
    /// fetching more than `PEEK_BLOCKS` beyond `HEAD_BLOCKS`.
    pub(crate) fn warm_at(&self, at: Duration) -> io::Result<()> {
        let offset = {
            let state = self.owner.0.state.lock().unwrap();
            if state.cancelled {
                return Err(cancelled());
            }
            state
                .segment_index
                .as_ref()
                .and_then(|idx| idx.offset_at(at))
        };
        let Some(offset) = offset else {
            return Ok(());
        };
        let mut reader = self.peek_reader();
        reader.seek(SeekFrom::Start(offset as u64))?;
        let mut probe = [0u8; 1];
        let _ = reader.read(&mut probe)?;
        Ok(())
    }

    /// Limits read-ahead to `HEAD_BLOCKS` (~10 s) while a track is only prefetched,
    /// or unlocks full streaming once promoted to current playback.
    pub(crate) fn set_head_only(&self, head_only: bool) {
        let mut state = self.owner.0.state.lock().unwrap();
        state.head_only = head_only;
        if !head_only {
            state.peeked.clear();
            self.owner.0.work.notify_one();
        }
    }

    /// Registers the currently playing source so a prefetched track pauses its
    /// background downloads while the current song is actively filling its buffer.
    pub(crate) fn set_yield_to(&self, current: Option<RangeSource>) {
        let mut state = self.owner.0.state.lock().unwrap();
        state.yield_to = current.map(|src| Arc::downgrade(&src.owner.0));
    }
}

struct Shared {
    length: usize,
    duration: Option<Duration>,
    refused: AtomicBool,
    state: Mutex<State>,
    available: Condvar,
    work: Notify,
}

impl Shared {
    fn is_filling_window(&self) -> bool {
        let state = self.state.lock().unwrap();
        if state.cancelled || state.head_only {
            return false;
        }
        let read_ahead = if cfg!(target_os = "android") && state.frontier > 0 {
            ANDROID_READ_AHEAD
        } else {
            READ_AHEAD
        };
        let end = (state.frontier + read_ahead + 1).min(state.blocks.len());
        (state.frontier..end)
            .any(|i| matches!(state.blocks[i], BlockState::Missing | BlockState::Pending))
    }

    fn cancel(&self) {
        self.state.lock().unwrap().cancelled = true;
        self.available.notify_all();
        self.work.notify_one();
    }

    fn span(&self, index: usize) -> Range<usize> {
        let start = block_start(index);
        let size = if index == 0 { FIRST_BLOCK } else { BLOCK };
        start..(start + size).min(self.length)
    }
}

struct State {
    cancelled: bool,
    blocks: Vec<BlockState>,
    demand: VecDeque<(usize, Weak<ReaderCancellation>)>,
    frontier: usize,
    segment_index: Option<SegmentIndex>,
    seek_hint: Option<(usize, Weak<ReaderCancellation>)>,
    next_reader: u64,
    ready_order: VecDeque<usize>,
    cache_limit: Option<usize>,
    evicted: bool,
    cache_target: Option<(u64, crate::audio_cache::AudioCacheHeader)>,
    head_only: bool,
    peeked: Vec<usize>,
    yield_to: Option<Weak<Shared>>,
}

enum BlockRequest {
    Owned(usize, Arc<ReaderCancellation>),
    Normal(usize),
}

impl BlockRequest {
    fn index(&self) -> usize {
        match *self {
            Self::Owned(index, _) | Self::Normal(index) => index,
        }
    }
}

impl State {
    fn store_ready(&mut self, index: usize, bytes: Vec<u8>) {
        self.blocks[index] = BlockState::Ready(bytes);
        if let Some(limit) = self.cache_limit {
            // Keep the first range for format probing and the seek index.
            if index != 0 {
                self.ready_order.push_back(index);
            }
            while self.ready_order.len() >= limit.max(2) {
                if let Some(older) = self.ready_order.pop_front() {
                    self.blocks[older] = BlockState::Missing;
                    self.evicted = true;
                }
            }
        }
    }

    fn take_complete_for_cache(
        &mut self,
        expected_len: usize,
    ) -> Option<(u64, crate::audio_cache::AudioCacheHeader, Vec<u8>)> {
        if self.evicted || self.cancelled || self.cache_target.is_none() {
            return None;
        }
        if !self
            .blocks
            .iter()
            .all(|b| matches!(b, BlockState::Ready(_)))
        {
            return None;
        }
        let (epoch, header) = self.cache_target.take()?;
        let mut all = Vec::with_capacity(expected_len);
        for block in &self.blocks {
            if let BlockState::Ready(bytes) = block {
                all.extend_from_slice(bytes);
            }
        }
        (all.len() == expected_len).then_some((epoch, header, all))
    }

    fn touch_ready(&mut self, index: usize) {
        if self.cache_limit.is_some()
            && index != 0
            && self.frontier != index
            && let Some(position) = self.ready_order.iter().position(|&ready| ready == index)
        {
            self.ready_order.remove(position);
            self.ready_order.push_back(index);
        }
    }

    fn can_request(&mut self, index: usize, reader: &ReaderCancellation) -> bool {
        if let BlockState::Failed { error, next_reader } = self.blocks[index]
            && reader.id >= next_reader
            && retryable_range_error(error)
        {
            self.blocks[index] = BlockState::Missing;
        }
        matches!(self.blocks[index], BlockState::Missing)
    }

    fn request(&mut self, index: usize, reader: &Arc<ReaderCancellation>) {
        if self.can_request(index, reader) {
            self.demand.retain(|(queued, _)| *queued != index);
            self.demand.push_back((index, Arc::downgrade(reader)));
        }
    }

    fn next_block(&mut self, in_flight: usize) -> Option<BlockRequest> {
        if in_flight >= WORKERS {
            return None;
        }
        if let Some((index, owner)) = self.seek_hint.take()
            && let Some(owner) = owner.upgrade()
            && !owner.is_cancelled()
            && matches!(self.blocks[index], BlockState::Missing)
        {
            return Some(BlockRequest::Owned(index, owner));
        }
        while let Some((index, owner)) = self.demand.pop_back() {
            if let Some(owner) = owner.upgrade()
                && !owner.is_cancelled()
                && matches!(self.blocks[index], BlockState::Missing)
                && (!self.head_only || index < HEAD_BLOCKS || self.peeked.contains(&index))
            {
                return Some(BlockRequest::Owned(index, owner));
            }
        }
        // Prioritize the initial block and reserve one slot for a decoder seek.
        if in_flight >= WORKERS - 1 {
            return None;
        }
        if self.frontier == 0 && matches!(self.blocks.first(), Some(BlockState::Missing)) {
            return Some(BlockRequest::Normal(0));
        }
        if matches!(self.blocks.get(self.frontier), Some(BlockState::Missing)) {
            return Some(BlockRequest::Normal(self.frontier));
        }
        let max_end = if self.head_only {
            HEAD_BLOCKS.min(self.blocks.len())
        } else {
            self.blocks.len()
        };
        let read_ahead = if cfg!(target_os = "android") && self.frontier > 0 {
            ANDROID_READ_AHEAD
        } else {
            READ_AHEAD
        };
        let end = (self.frontier + read_ahead + 1).min(max_end);
        (self.frontier + 1..end)
            .find(|&index| matches!(self.blocks[index], BlockState::Missing))
            .map(BlockRequest::Normal)
    }
}

enum BlockState {
    Missing,
    Pending,
    Ready(Vec<u8>),
    Failed {
        error: io::ErrorKind,
        next_reader: u64,
    },
}

fn block_start(index: usize) -> usize {
    if index == 0 {
        0
    } else {
        FIRST_BLOCK + (index - 1) * BLOCK
    }
}

fn block_at(position: usize) -> usize {
    if position < FIRST_BLOCK {
        0
    } else {
        1 + (position - FIRST_BLOCK) / BLOCK
    }
}

/// Each decoder gets its own cursor over the cached blocks. A clone can observe
/// I/O failure of that decoder after its reader has moved into the demuxer.
#[derive(Clone)]
pub(crate) struct RangeReader {
    shared: Arc<Shared>,
    failed: Arc<AtomicBool>,
    cancelled: Arc<ReaderCancellation>,
    position: u64,
}

struct ReaderCancellation {
    id: u64,
    stopped: AtomicBool,
    changed: Notify,
}

impl ReaderCancellation {
    fn is_cancelled(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            if self.is_cancelled() {
                return;
            }
            changed.await;
        }
    }
}

impl RangeReader {
    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub(crate) fn guard(&self) -> ReaderGuard {
        ReaderGuard(self.clone())
    }

    /// Gives the worker an early range hint for a time covered by the MP4 index.
    /// The hint leaves the reader and its sequential read-ahead position intact.
    pub(crate) fn prioritize_time(&self, position: Duration) {
        let mut state = self.shared.state.lock().unwrap();
        if state.cancelled || self.cancelled.is_cancelled() {
            return;
        }
        let index = state
            .segment_index
            .as_ref()
            .and_then(|index| index.offset_at(position))
            .map(block_at);
        state.seek_hint = index
            .filter(|&index| state.can_request(index, &self.cancelled))
            .map(|index| (index, Arc::downgrade(&self.cancelled)));
        if state.seek_hint.is_some() {
            self.shared.work.notify_one();
        }
    }
}

/// Cancels one decoder while leaving its shared block cache usable by others.
pub(crate) struct ReaderGuard(RangeReader);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let _state = self.0.shared.state.lock().unwrap();
        self.0.cancelled.cancel();
        self.0.shared.available.notify_all();
        self.0.shared.work.notify_one();
    }
}

impl Read for RangeReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.position >= self.shared.length as u64 {
            return Ok(0);
        }
        let position = self.position as usize;
        let index = block_at(position);
        let mut state = self.shared.state.lock().unwrap();
        if self.cancelled.is_cancelled() {
            return Err(cancelled());
        }
        loop {
            if state.cancelled || self.cancelled.is_cancelled() {
                return Err(cancelled());
            }
            state.can_request(index, &self.cancelled);
            match &state.blocks[index] {
                BlockState::Ready(bytes) => {
                    let offset = position - block_start(index);
                    let count = output.len().min(bytes.len() - offset);
                    output[..count].copy_from_slice(&bytes[offset..offset + count]);
                    self.position += count as u64;
                    state.touch_ready(index);
                    state.frontier = index;
                    self.shared.work.notify_one();
                    return Ok(count);
                }
                BlockState::Failed { error, .. } => {
                    crate::android_diag(&format!(
                        "range read failed block={index} pos={position} len={} err={error:?}",
                        self.shared.length
                    ));
                    self.failed.store(true, Ordering::Release);
                    return Err(io::Error::new(
                        *error,
                        "no se pudo descargar el bloque de audio",
                    ));
                }
                BlockState::Missing => {
                    state.request(index, &self.cancelled);
                    self.shared.work.notify_one();
                    let (guard, timeout) = self
                        .shared
                        .available
                        .wait_timeout(state, RANGE_READ_WAIT_TIMEOUT)
                        .unwrap();
                    state = guard;
                    if timeout.timed_out()
                        && matches!(
                            state.blocks[index],
                            BlockState::Missing | BlockState::Pending
                        )
                    {
                        crate::android_diag(&format!(
                            "range wait timeout block={index} pos={position} len={}",
                            self.shared.length
                        ));
                        self.failed.store(true, Ordering::Release);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "tiempo de espera agotado al descargar el bloque de audio",
                        ));
                    }
                }
                BlockState::Pending => {
                    let (guard, timeout) = self
                        .shared
                        .available
                        .wait_timeout(state, RANGE_READ_WAIT_TIMEOUT)
                        .unwrap();
                    state = guard;
                    if timeout.timed_out()
                        && matches!(
                            state.blocks[index],
                            BlockState::Missing | BlockState::Pending
                        )
                    {
                        crate::android_diag(&format!(
                            "range wait timeout block={index} pos={position} len={}",
                            self.shared.length
                        ));
                        self.failed.store(true, Ordering::Release);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "tiempo de espera agotado al descargar el bloque de audio",
                        ));
                    }
                }
            }
        }
    }
}

impl Seek for RangeReader {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => (self.shared.length as u64).checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "posición de audio inválida"))?;
        let mut state = self.shared.state.lock().unwrap();
        if state.cancelled || self.cancelled.is_cancelled() {
            return Err(cancelled());
        }
        self.position = position;
        if position < self.shared.length as u64 {
            let index = block_at(position as usize);
            state.request(index, &self.cancelled);
            self.shared.work.notify_one();
        }
        Ok(position)
    }
}

/// Non-blocking reader serving strictly already-buffered blocks from memory.
pub(crate) struct InMemoryRangeReader {
    shared: Arc<Shared>,
    position: u64,
}

impl Read for InMemoryRangeReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.position >= self.shared.length as u64 {
            return Ok(0);
        }
        let position = self.position as usize;
        let index = block_at(position);
        let state = self.shared.state.lock().unwrap();
        if state.cancelled {
            return Err(cancelled());
        }
        match &state.blocks[index] {
            BlockState::Ready(bytes) => {
                let offset = position - block_start(index);
                let count = output.len().min(bytes.len() - offset);
                output[..count].copy_from_slice(&bytes[offset..offset + count]);
                self.position += count as u64;
                Ok(count)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "bloque no disponible en memoria",
            )),
        }
    }
}

impl Seek for InMemoryRangeReader {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => (self.shared.length as u64).checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "posición de audio inválida"))?;
        self.position = position;
        Ok(position)
    }
}

/// Bounded prefetch reader: may request at most `PEEK_BLOCKS` missing blocks beyond
/// `HEAD_BLOCKS` while `head_only` is active, preventing index scans on cueless streams
/// (such as WebM) from downloading an entire prefetched song.
pub(crate) struct PeekReader {
    _owner: Arc<Owner>,
    shared: Arc<Shared>,
    cancelled: Arc<ReaderCancellation>,
    position: u64,
}

impl Drop for PeekReader {
    fn drop(&mut self) {
        let _state = self.shared.state.lock().unwrap();
        self.cancelled.cancel();
        self.shared.available.notify_all();
        self.shared.work.notify_one();
    }
}

impl Read for PeekReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.position >= self.shared.length as u64 {
            return Ok(0);
        }
        let position = self.position as usize;
        let index = block_at(position);
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if state.cancelled || self.cancelled.is_cancelled() {
                return Err(cancelled());
            }
            state.can_request(index, &self.cancelled);
            match &state.blocks[index] {
                BlockState::Ready(bytes) => {
                    let offset = position - block_start(index);
                    let count = output.len().min(bytes.len() - offset);
                    output[..count].copy_from_slice(&bytes[offset..offset + count]);
                    self.position += count as u64;
                    state.touch_ready(index);
                    return Ok(count);
                }
                BlockState::Failed { error, .. } => {
                    return Err(io::Error::new(
                        *error,
                        "no se pudo leer el bloque de precarga",
                    ));
                }
                BlockState::Missing => {
                    if state.head_only && index >= HEAD_BLOCKS && !state.peeked.contains(&index) {
                        if state.peeked.len() >= PEEK_BLOCKS {
                            return Err(io::Error::other("peeked past its budget"));
                        }
                        state.peeked.push(index);
                    }
                    state.request(index, &self.cancelled);
                    self.shared.work.notify_one();
                    let (guard, timeout) = self
                        .shared
                        .available
                        .wait_timeout(state, RANGE_READ_WAIT_TIMEOUT)
                        .unwrap();
                    state = guard;
                    if timeout.timed_out()
                        && matches!(
                            state.blocks[index],
                            BlockState::Missing | BlockState::Pending
                        )
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "tiempo de espera agotado en la precarga",
                        ));
                    }
                }
                BlockState::Pending => {
                    let (guard, timeout) = self
                        .shared
                        .available
                        .wait_timeout(state, RANGE_READ_WAIT_TIMEOUT)
                        .unwrap();
                    state = guard;
                    if timeout.timed_out()
                        && matches!(
                            state.blocks[index],
                            BlockState::Missing | BlockState::Pending
                        )
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "tiempo de espera agotado en la precarga",
                        ));
                    }
                }
            }
        }
    }
}

impl Seek for PeekReader {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => (self.shared.length as u64).checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "posición de audio inválida"))?;
        self.position = position;
        Ok(position)
    }
}

fn cancelled() -> io::Error {
    // `Read::read_exact` retries Interrupted, so cancellation uses a terminal error.
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "se canceló la descarga de audio",
    )
}

async fn run_worker(owner: &Owner, client: Client, url: Url, refresher: Option<UrlRefresher>) {
    let shared = &owner.0;
    let current_url = Arc::new(tokio::sync::Mutex::new((url, 0_u64)));
    let mut requests = JoinSet::new();
    loop {
        let should_yield = {
            let state = shared.state.lock().unwrap();
            if state.cancelled {
                return;
            }
            state
                .yield_to
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|other| !Arc::ptr_eq(&other, shared) && other.is_filling_window())
        };
        if should_yield {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        {
            let mut state = shared.state.lock().unwrap();
            if state.cancelled {
                return;
            }
            while let Some(request) = state.next_block(requests.len()) {
                let index = request.index();
                state.blocks[index] = BlockState::Pending;
                let span = shared.span(index);
                let length = shared.length;
                let client = client.clone();
                let current_url = Arc::clone(&current_url);
                let refresher = refresher.clone();
                requests.spawn(async move {
                    let download =
                        fetch_with_refresh(&client, current_url, refresher, span, length);
                    let result = match &request {
                        BlockRequest::Owned(_, reader) => tokio::select! {
                            _ = reader.wait() => None,
                            result = download => Some(result),
                        },
                        BlockRequest::Normal(_) => Some(download.await),
                    };
                    (request, result)
                });
            }
        }
        tokio::select! {
            _ = shared.work.notified() => {}
            result = requests.join_next(), if !requests.is_empty() => {
                let Some(Ok((request, result))) = result else { return };
                let index = request.index();
                let segment_index = if index == 0 {
                    result.as_ref().and_then(|result| result.as_ref().ok())
                        .and_then(|bytes| SegmentIndex::parse(bytes, shared.length))
                } else {
                    None
                };
                let mut state = shared.state.lock().unwrap();
                if index == 0 {
                    state.segment_index = segment_index;
                }
                match result {
                    Some(Ok(bytes)) => {
                        state.store_ready(index, bytes);
                        if let Some((epoch, header, full)) = state.take_complete_for_cache(shared.length) {
                            tokio::task::spawn_blocking(move || {
                                crate::audio_cache::put(epoch, header, &full);
                            });
                        }
                    }
                    Some(Err(error)) => {
                        if error == io::ErrorKind::PermissionDenied {
                            shared.refused.store(true, Ordering::Release);
                            if shared.span(index).start >= 1_048_576 {
                                crate::native_source::enable_visionos_hls();
                            }
                        }
                        crate::android_diag(&format!(
                            "range block failed idx={index} err={error:?} next_reader={}",
                            state.next_reader
                        ));
                        state.blocks[index] = BlockState::Failed { error, next_reader: state.next_reader };
                    }
                    None => state.blocks[index] = BlockState::Missing,
                }
                shared.available.notify_all();
            }
        }
    }
}

async fn fetch_with_refresh(
    client: &Client,
    current_url: Arc<tokio::sync::Mutex<(Url, u64)>>,
    refresher: Option<UrlRefresher>,
    span: Range<usize>,
    total: usize,
) -> Result<Vec<u8>, io::ErrorKind> {
    let mut last_error = io::ErrorKind::ConnectionAborted;
    let mut tried_second_host = false;
    for attempt in 0..=MAX_URL_REFRESHES {
        let (url, generation) = {
            let guard = current_url.lock().await;
            (guard.0.clone(), guard.1)
        };
        match fetch(client, url.clone(), span.clone(), total).await {
            Ok(bytes) => return Ok(bytes),
            // If the current googlevideo host stalls or refuses the connection, try
            // the secondary cluster named in `mn`/`fvip` (same strategy as aeri).
            Err(error)
                if !tried_second_host
                    && matches!(
                        error,
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
            {
                tried_second_host = true;
                if let Some(alt_url) = second_host(&url) {
                    crate::android_diag(&format!(
                        "range second_host span={}-{} from={:?} to={:?}",
                        span.start,
                        span.end - 1,
                        url.host_str(),
                        alt_url.host_str()
                    ));
                    if let Ok(bytes) = fetch(client, alt_url.clone(), span.clone(), total).await {
                        let mut guard = current_url.lock().await;
                        if guard.1 == generation {
                            guard.0 = alt_url;
                        }
                        return Ok(bytes);
                    }
                }
                last_error = error;
                if attempt < MAX_URL_REFRESHES
                    && let Some(refresher) = refresher.as_ref()
                {
                    let refreshed = {
                        let mut guard = current_url.lock().await;
                        if guard.1 != generation {
                            Some(guard.0.clone())
                        } else if let Some(new_url) = refresher(error).await {
                            guard.0 = new_url.clone();
                            guard.1 = guard.1.wrapping_add(1);
                            Some(new_url)
                        } else {
                            None
                        }
                    };
                    if refreshed.is_none() {
                        return Err(error);
                    }
                } else {
                    return Err(error);
                }
            }
            // A stale source may return 403, time out, or truncate ranges. Renew it
            // up to MAX_URL_REFRESHES times and resume at the exact byte offset.
            Err(error)
                if attempt < MAX_URL_REFRESHES
                    && (error == io::ErrorKind::PermissionDenied
                        || retryable_range_error(error)) =>
            {
                crate::android_diag(&format!(
                    "range refresh attempt={} span={}-{} err={error:?}",
                    attempt + 1,
                    span.start,
                    span.end - 1
                ));
                last_error = error;
                let Some(refresher) = refresher.as_ref() else {
                    return Err(error);
                };
                let refreshed = {
                    let mut guard = current_url.lock().await;
                    if guard.1 != generation {
                        Some(guard.0.clone())
                    } else if let Some(new_url) = refresher(error).await {
                        guard.0 = new_url.clone();
                        guard.1 = guard.1.wrapping_add(1);
                        Some(new_url)
                    } else {
                        None
                    }
                };
                if refreshed.is_none() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error)
}

/// Switches a googlevideo URL to the secondary cluster named in `mn`/`fvip`,
/// matching YouTube's web player fallback and `grapedjuice/aeri`'s `second_host`.
pub(crate) fn second_host(url: &Url) -> Option<Url> {
    let host = url.host_str()?;
    if !host.ends_with(".googlevideo.com") {
        return None;
    }
    let param = |name: &str| -> Option<String> {
        if let Some((_, value)) = url.query_pairs().find(|(k, _)| k == name) {
            return Some(value.into_owned());
        }
        let mut parts = url.path_segments()?;
        parts.find(|p| *p == name)?;
        parts.next().map(str::to_owned)
    };
    let mn = param("mn")?;
    let cluster = mn.split(',').nth(1)?;
    let server = param("fvip")?;
    if !cluster.starts_with("sn-")
        || cluster.is_empty()
        || !cluster
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        || server.is_empty()
        || !server.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let next_host = format!("rr{server}---{cluster}.googlevideo.com");
    if next_host == host {
        return None;
    }
    let mut updated = url.clone();
    updated.set_host(Some(&next_host)).ok()?;
    Some(updated)
}

async fn fetch(
    client: &Client,
    url: Url,
    span: Range<usize>,
    total: usize,
) -> Result<Vec<u8>, io::ErrorKind> {
    let mut last_error = io::ErrorKind::ConnectionAborted;
    for attempt in 0..RANGE_FETCH_ATTEMPTS {
        match fetch_once(client, url.clone(), span.clone(), total).await {
            Ok(bytes) => return Ok(bytes),
            Err(error) if retryable_range_error(error) && attempt + 1 < RANGE_FETCH_ATTEMPTS => {
                last_error = error;
                // Quadratic backoff matching grapedjuice/aeri (400ms * attempt^2, ~22s total).
                let factor = ((attempt + 1) * (attempt + 1)) as u32;
                tokio::time::sleep(RANGE_RETRY_BASE.saturating_mul(factor)).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error)
}

fn is_googlevideo_host(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.ends_with(".googlevideo.com"))
}

fn with_googlevideo_range(url: &Url, span: Range<usize>) -> Url {
    let mut updated = url.clone();
    let range_value = format!("{}-{}", span.start, span.end - 1);
    let pairs: Vec<(String, String)> = updated
        .query_pairs()
        .filter(|(k, _)| k != "range")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = updated.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("range", &range_value);
    }
    updated
}

async fn fetch_once(
    client: &Client,
    mut url: Url,
    span: Range<usize>,
    total: usize,
) -> Result<Vec<u8>, io::ErrorKind> {
    let expected = span.len();
    let use_query_range = is_googlevideo_host(&url);
    let mut response = {
        let mut hops = 0usize;
        loop {
            let request_url = if use_query_range {
                with_googlevideo_range(&url, span.clone())
            } else {
                url.clone()
            };
            let mut req = client.get(request_url).header(ACCEPT_ENCODING, "identity");
            if !use_query_range {
                req = req.header(RANGE, format!("bytes={}-{}", span.start, span.end - 1));
            }
            let resp = tokio::time::timeout(STALL_TIMEOUT, req.send())
                .await
                .map_err(|_| {
                    crate::android_diag(&format!(
                        "range send stall span={}-{} host={:?}",
                        span.start,
                        span.end - 1,
                        url.host_str()
                    ));
                    io::ErrorKind::TimedOut
                })?
                .map_err(|err| {
                    let kind = network_error(err);
                    crate::android_diag(&format!(
                        "range send err span={}-{} host={:?} kind={kind:?}",
                        span.start,
                        span.end - 1,
                        url.host_str()
                    ));
                    kind
                })?;
            if resp.status().is_redirection() && hops < MAX_REDIRECTS {
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok());
                crate::android_diag(&format!(
                    "range redirect status={} hop={} span={}-{} has_loc={}",
                    resp.status(),
                    hops + 1,
                    span.start,
                    span.end - 1,
                    loc.is_some()
                ));
                let Some(next) = loc
                    .and_then(|location| url.join(location).ok())
                    .filter(|next| is_allowed_redirect(&url, next))
                else {
                    return Err(io::ErrorKind::InvalidData);
                };
                url = next;
                hops += 1;
                continue;
            }
            break resp;
        }
    };
    let status = response.status();
    match status {
        StatusCode::PARTIAL_CONTENT => {
            if !use_query_range {
                let wanted = format!("bytes {}-{}/{total}", span.start, span.end - 1);
                let actual = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok());
                if actual != Some(wanted.as_str()) {
                    crate::android_diag(&format!(
                        "range mismatch wanted={wanted} actual={actual:?}"
                    ));
                    return Err(io::ErrorKind::InvalidData);
                }
            }
        }
        StatusCode::OK if expected == total || use_query_range => {}
        StatusCode::TOO_MANY_REQUESTS => {
            crate::android_diag(&format!(
                "range HTTP 429 span={}-{}",
                span.start,
                span.end - 1
            ));
            return Err(io::ErrorKind::WouldBlock);
        }
        status if status.is_server_error() => {
            crate::android_diag(&format!(
                "range HTTP {status} span={}-{}",
                span.start,
                span.end - 1
            ));
            return Err(io::ErrorKind::ConnectionAborted);
        }
        status if status.is_client_error() => {
            crate::android_diag(&format!(
                "range HTTP {status} span={}-{} host={:?}",
                span.start,
                span.end - 1,
                url.host_str()
            ));
            return Err(
                if matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
                    io::ErrorKind::PermissionDenied
                } else {
                    io::ErrorKind::InvalidInput
                },
            );
        }
        _ => {
            crate::android_diag(&format!(
                "range unexpected HTTP {status} span={}-{}",
                span.start,
                span.end - 1
            ));
            return Err(io::ErrorKind::InvalidData);
        }
    }
    if response
        .content_length()
        .is_some_and(|length| length != expected as u64)
    {
        crate::android_diag(&format!(
            "range cl mismatch expected={expected} actual={:?} span={}-{}",
            response.content_length(),
            span.start,
            span.end - 1
        ));
        return Err(io::ErrorKind::InvalidData);
    }
    let mut bytes = Vec::with_capacity(expected);
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
        .await
        .map_err(|_| {
            crate::android_diag(&format!(
                "range chunk stall span={}-{} got={}/{}",
                span.start,
                span.end - 1,
                bytes.len(),
                expected
            ));
            io::ErrorKind::TimedOut
        })?
        .map_err(|err| {
            let kind = network_error(err);
            crate::android_diag(&format!(
                "range chunk err span={}-{} got={}/{} kind={kind:?}",
                span.start,
                span.end - 1,
                bytes.len(),
                expected
            ));
            kind
        })?
    {
        if chunk.len() > expected - bytes.len() {
            crate::android_diag(&format!(
                "range overflow span={}-{} got={} chunk={}",
                span.start,
                span.end - 1,
                bytes.len(),
                chunk.len()
            ));
            return Err(io::ErrorKind::InvalidData);
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() != expected {
        crate::android_diag(&format!(
            "range short body span={}-{} got={}/{}",
            span.start,
            span.end - 1,
            bytes.len(),
            expected
        ));
        return Err(io::ErrorKind::UnexpectedEof);
    }
    Ok(bytes)
}

fn is_allowed_redirect(origin: &Url, target: &Url) -> bool {
    if target.username() != "" || target.password().is_some() || target.fragment().is_some() {
        return false;
    }
    if target.scheme() == "https"
        && target
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
        && target.port().is_none()
    {
        return true;
    }
    origin.scheme() == target.scheme()
        && origin.host_str() == target.host_str()
        && origin.port_or_known_default() == target.port_or_known_default()
}

fn retryable_range_error(error: io::ErrorKind) -> bool {
    matches!(
        error,
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::InvalidData
    )
}

fn network_error(error: reqwest::Error) -> io::ErrorKind {
    if error.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::ConnectionAborted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::task::spawn_blocking;
    use tokio::time::{sleep, timeout};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const DEADLINE: Duration = Duration::from_secs(3);
    const SLOW: Duration = Duration::from_secs(15);

    fn segment_index(version: u8, offset: u64, references: &[(u32, u32)]) -> Vec<u8> {
        let mut index = vec![0, 0, 0, 0, b's', b'i', b'd', b'x', version, 0, 0, 0];
        index.extend(1_u32.to_be_bytes());
        index.extend(1_000_u32.to_be_bytes());
        if version == 0 {
            index.extend(2_000_u32.to_be_bytes());
            index.extend(u32::try_from(offset).unwrap().to_be_bytes());
        } else {
            index.extend(2_000_u64.to_be_bytes());
            index.extend(offset.to_be_bytes());
        }
        index.extend(0_u16.to_be_bytes());
        index.extend(u16::try_from(references.len()).unwrap().to_be_bytes());
        for &(size, duration) in references {
            index.extend(size.to_be_bytes());
            index.extend(duration.to_be_bytes());
            index.extend(0_u32.to_be_bytes());
        }
        let len = u32::try_from(index.len()).unwrap().to_be_bytes();
        index[..4].copy_from_slice(&len);
        index
    }

    #[test]
    fn maps_segment_index_time_across_versions_and_rejects_bad_bounds() {
        for version in [0, 1] {
            let mut prefix = b"\0\0\0\x08ftyp".to_vec();
            prefix.extend(segment_index(version, 32, &[(150, 1500), (220, 2000)]));
            let first = prefix.len() + 32;
            let index = SegmentIndex::parse(&prefix, first + 370).unwrap();
            assert_eq!(index.offset_at(Duration::from_millis(1499)), Some(first));
            assert_eq!(
                index.offset_at(Duration::from_millis(1500)),
                Some(first + 150)
            );
            assert_eq!(index.offset_at(Duration::from_millis(3500)), None);
            assert!(SegmentIndex::parse(&prefix, first + 369).is_none());
            assert!(SegmentIndex::parse(&prefix[..prefix.len() - 1], first + 370).is_none());
        }
        let nested = segment_index(0, 0, &[(0x8000_0040, 500), (100, 1000)]);
        let index = SegmentIndex::parse(&nested, nested.len() + 164).unwrap();
        assert_eq!(index.offset_at(Duration::from_millis(200)), None);
        assert_eq!(
            index.offset_at(Duration::from_millis(500)),
            Some(nested.len() + 64)
        );
    }

    #[tokio::test]
    async fn replacing_an_indexed_target_frees_the_priority_slot() {
        let length = 2 * 1024 * 1024;
        let target = FIRST_BLOCK + 5 * BLOCK;
        let replacement = target + BLOCK;
        let references = [(BLOCK as u32, 3000), (64, 3000)];
        let header_length = segment_index(0, 0, &references).len();
        let index = segment_index(0, (target - header_length) as u64, &references);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                let (start, end) = requested_span(request);
                let mut body = vec![0; end - start + 1];
                if start == 0 {
                    body[..index.len()].copy_from_slice(&index);
                }
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", format!("bytes {start}-{end}/{length}"))
                    .set_body_bytes(body)
                    .set_delay(if start == 0 || start == replacement {
                        Duration::ZERO
                    } else {
                        SLOW
                    })
            })
            .mount(&server)
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let audio = RangeSource::new(client, reqwest::Url::parse(&server.uri()).unwrap(), length);
        let mut reader = audio.reader();
        let reader = timeout(
            DEADLINE,
            spawn_blocking(move || {
                reader.read_exact(&mut [0]).unwrap();
                reader
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let guard = reader.guard();
        timeout(DEADLINE, async {
            while server.received_requests().await.unwrap().len() < WORKERS {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        reader.prioritize_time(Duration::from_millis(2500));

        timeout(DEADLINE, async {
            while !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| requested_span(request).0 == target)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(guard);
        let reader = audio.reader();
        reader.prioritize_time(Duration::from_millis(4500));
        timeout(DEADLINE, async {
            while !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| requested_span(request).0 == replacement)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    fn sample(offset: usize) -> u8 {
        (offset % 251) as u8
    }

    fn requested_span(request: &Request) -> (usize, usize) {
        let range = request.headers[reqwest::header::RANGE]
            .to_str()
            .unwrap()
            .strip_prefix("bytes=")
            .unwrap();
        let (start, end) = range.split_once('-').unwrap();
        (start.parse().unwrap(), end.parse().unwrap())
    }

    async fn source(
        length: usize,
        delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
    ) -> (MockServer, RangeSource) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                let (start, end) = requested_span(request);
                assert!(end < length);
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", format!("bytes {start}-{end}/{length}"))
                    .set_body_bytes((start..=end).map(sample).collect::<Vec<_>>())
                    .set_delay(delay(start))
            })
            .mount(&server)
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = reqwest::Url::parse(&server.uri()).unwrap();
        (server, RangeSource::new(client, url, length))
    }

    #[tokio::test]
    async fn first_block_is_available_while_background_ranges_are_delayed() {
        let (server, audio) = source(
            1024 * 1024,
            |start| {
                if start == 0 { Duration::ZERO } else { SLOW }
            },
        )
        .await;
        let mut reader = audio.reader();
        let bytes = timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut bytes = vec![0; 64 * 1024];
                reader.read_exact(&mut bytes).unwrap();
                bytes
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bytes, (0..64 * 1024).map(sample).collect::<Vec<_>>());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requested_span(&requests[0]), (0, 64 * 1024 - 1));
    }

    #[tokio::test]
    async fn measures_cold_and_cached_seek_with_a_delayed_local_range() {
        let target = FIRST_BLOCK + 6 * BLOCK;
        let (_server, audio) = source(target + 2 * BLOCK, move |start| {
            if start == target {
                Duration::from_millis(80)
            } else {
                Duration::ZERO
            }
        })
        .await;
        let (cold, warm) = spawn_blocking(move || {
            let mut timings = [Duration::ZERO; 2];
            for timing in &mut timings {
                let started = std::time::Instant::now();
                let mut reader = audio.reader();
                let _guard = reader.guard();
                reader.seek(SeekFrom::Start(target as u64)).unwrap();
                let mut bytes = [0];
                reader.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes[0], sample(target));
                *timing = started.elapsed();
            }
            (timings[0], timings[1])
        })
        .await
        .unwrap();
        println!("range seek: cold={cold:?}, cached={warm:?}");
        assert!(cold >= Duration::from_millis(80));
        assert!(warm < cold);
    }

    #[tokio::test]
    async fn reads_sequentially_across_blocks_and_stops_at_the_exact_end() {
        let length = 64 * 1024 + 2 * 256 * 1024 + 17;
        let (_server, audio) = source(length, |_| Duration::ZERO).await;
        assert_eq!(audio.len(), length);
        let mut reader = audio.reader();
        let bytes = timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).unwrap();
                bytes
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bytes, (0..length).map(sample).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn seek_prioritizes_a_far_block_and_reuses_an_earlier_block() {
        let later = 64 * 1024 + 5 * 256 * 1024;
        let (server, audio) = source(2 * 1024 * 1024, move |first| {
            if first > 0 && first < later {
                SLOW
            } else {
                Duration::ZERO
            }
        })
        .await;
        let mut reader = audio.reader();
        let mut reader = timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut byte = [0];
                reader.read_exact(&mut byte).unwrap();
                assert_eq!(byte[0], sample(0));
                reader
            }),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(DEADLINE, async {
            while server.received_requests().await.unwrap().len() < WORKERS {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        reader.seek(SeekFrom::Start((later + 31) as u64)).unwrap();
        timeout(DEADLINE, async {
            while !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| requested_span(request).0 == later)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut byte = [0];
                reader.read_exact(&mut byte).unwrap();
                assert_eq!(byte[0], sample(later + 31));
                reader.seek(SeekFrom::Start(51)).unwrap();
                reader.read_exact(&mut byte).unwrap();
                assert_eq!(byte[0], sample(51));
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| requested_span(request).0 == 0)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn dropping_the_last_source_wakes_a_reader_with_a_download_in_flight() {
        let (server, audio) = source(512 * 1024, |_| SLOW).await;
        let mut reader = audio.reader();
        let blocked = spawn_blocking(move || reader.read(&mut [0]));
        timeout(DEADLINE, async {
            while server.received_requests().await.unwrap().is_empty() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(audio);
        let error = timeout(DEADLINE, blocked)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn cancelling_one_decoder_keeps_the_shared_source_available() {
        let (server, audio) = source(
            1024 * 1024,
            |start| {
                if start == 0 { Duration::ZERO } else { SLOW }
            },
        )
        .await;
        let mut reader = audio.reader();
        let guard = reader.guard();
        let offset = FIRST_BLOCK + 2 * BLOCK;
        let blocked = spawn_blocking(move || {
            reader.seek(SeekFrom::Start(offset as u64)).unwrap();
            reader.read(&mut [0])
        });
        timeout(DEADLINE, async {
            while !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| requested_span(request).0 == offset)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        drop(guard);
        let error = timeout(DEADLINE, blocked)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        let mut replacement = audio.reader();
        let first = timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut byte = [0];
                replacement.read_exact(&mut byte).unwrap();
                byte[0]
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first, sample(0));
    }

    #[tokio::test]
    async fn a_new_reader_can_retry_a_block_after_transient_retries_are_exhausted() {
        let length = 512 * 1024;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                let (start, end) = requested_span(request);
                if start == 0 && count.fetch_add(1, Ordering::SeqCst) < RANGE_FETCH_ATTEMPTS {
                    return ResponseTemplate::new(503);
                }
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", format!("bytes {start}-{end}/{length}"))
                    .set_body_bytes((start..=end).map(sample).collect::<Vec<_>>())
            })
            .mount(&server)
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let audio = RangeSource::new(client, reqwest::Url::parse(&server.uri()).unwrap(), length);
        let mut first = audio.reader();
        let mut first = timeout(
            DEADLINE,
            spawn_blocking(move || {
                assert_eq!(
                    first.read(&mut [0]).unwrap_err().kind(),
                    io::ErrorKind::ConnectionAborted
                );
                first
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), RANGE_FETCH_ATTEMPTS);
        assert!(first.read(&mut [0]).is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), RANGE_FETCH_ATTEMPTS);
        let mut replacement = audio.reader();
        timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut bytes = [0; 2];
                replacement.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, [sample(0), sample(1)]);
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), RANGE_FETCH_ATTEMPTS + 1);
    }

    #[tokio::test]
    async fn replacing_a_byte_seek_releases_its_request_slot_without_a_segment_index() {
        let first = FIRST_BLOCK + 4 * BLOCK;
        let replacement = first + BLOCK;
        let (server, audio) = source(replacement + 123, move |start| {
            if start == 0 || start == replacement {
                Duration::ZERO
            } else {
                SLOW
            }
        })
        .await;
        let mut old = audio.reader();
        let guard = old.guard();
        let mut old = timeout(
            DEADLINE,
            spawn_blocking(move || {
                old.read_exact(&mut [0]).unwrap();
                old
            }),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(DEADLINE, async {
            while server.received_requests().await.unwrap().len() < WORKERS {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let abandoned = spawn_blocking(move || {
            old.seek(SeekFrom::Start(first as u64)).unwrap();
            old.read(&mut [0])
        });
        timeout(DEADLINE, async {
            while !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| requested_span(request).0 == first)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(guard);
        assert_eq!(
            timeout(DEADLINE, abandoned)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        let mut next = audio.reader();
        let started = std::time::Instant::now();
        timeout(
            DEADLINE,
            spawn_blocking(move || {
                let mut bytes = [0; 2];
                next.seek(SeekFrom::Start(replacement as u64)).unwrap();
                next.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, [sample(replacement), sample(replacement + 1)]);
            }),
        )
        .await
        .unwrap()
        .unwrap();
        eprintln!(
            "replacement range read completed in {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn forbidden_range_recovers_with_authorized_source_at_the_same_offset() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/guest"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/authorized"))
            .and(wiremock::matchers::header("range", "bytes=1048576-1048578"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 1048576-1048578/2097152")
                    .set_body_bytes(vec![5, 6, 7]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = Url::parse(&server.uri()).unwrap();
        let guest = Arc::new(tokio::sync::Mutex::new((url.join("guest").unwrap(), 0)));
        let refresh: UrlRefresher = Arc::new(move |reason| {
            let authorized = url.join("authorized").unwrap();
            Box::pin(
                async move { (reason == io::ErrorKind::PermissionDenied).then_some(authorized) },
            )
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let bytes = fetch_with_refresh(
            &client,
            guest,
            Some(refresh),
            1_048_576..1_048_579,
            2_097_152,
        )
        .await;
        assert_eq!(bytes, Ok(vec![5, 6, 7]));
    }

    #[tokio::test]
    async fn resumes_the_same_range_after_the_original_source_stops_delivering_audio() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/old"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/fresh"))
            .and(wiremock::matchers::header("range", "bytes=1048576-1048578"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 1048576-1048578/2097152")
                    .set_body_bytes(vec![7, 8, 9]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = Url::parse(&server.uri()).unwrap();
        let old = Arc::new(tokio::sync::Mutex::new((url.join("old").unwrap(), 0)));
        let refresh: UrlRefresher = Arc::new(move |_| {
            let fresh = url.join("fresh").unwrap();
            Box::pin(async move { Some(fresh) })
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let result =
            fetch_with_refresh(&client, old, Some(refresh), 1_048_576..1_048_579, 2_097_152).await;
        assert_eq!(result, Ok(vec![7, 8, 9]));
    }

    #[tokio::test]
    async fn rejects_an_unexpected_content_range_without_delivering_bytes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 1-65536/524288")
                    .set_body_bytes(vec![0; 64 * 1024]),
            )
            .mount(&server)
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let audio = RangeSource::new(client, reqwest::Url::parse(&server.uri()).unwrap(), 524288);
        let mut reader = audio.reader();
        let observer = reader.clone();
        let error = timeout(DEADLINE, spawn_blocking(move || reader.read(&mut [0])))
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(observer.is_failed());
        assert!(!audio.reader().is_failed());
        audio.cancel();
    }

    #[tokio::test]
    async fn in_memory_reader_never_blocks_or_requests_missing_blocks() {
        let len = FIRST_BLOCK + BLOCK * 4;
        let client = Client::builder().no_proxy().build().unwrap();
        let source = RangeSource::new(
            client,
            Url::parse("https://example.com/a.m4a").unwrap(),
            len,
        );
        let mut reader = source.in_memory_reader();
        let mut buf = [0u8; 4];
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        {
            let mut state = source.owner.0.state.lock().unwrap();
            assert!(state.demand.is_empty());
            state.blocks[0] = BlockState::Ready(vec![42; FIRST_BLOCK]);
        }
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [42; 4]);
        reader.seek(SeekFrom::Start(FIRST_BLOCK as u64)).unwrap();
        assert_eq!(
            reader.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        source.cancel();
    }

    #[tokio::test]
    async fn peek_reader_stops_at_peek_blocks_budget_while_head_only() {
        let len = FIRST_BLOCK + BLOCK * 8;
        let client = Client::builder().no_proxy().build().unwrap();
        let source = RangeSource::new(
            client,
            Url::parse("https://example.com/b.webm").unwrap(),
            len,
        );
        source.set_head_only(true);
        {
            let mut state = source.owner.0.state.lock().unwrap();
            for i in 0..HEAD_BLOCKS {
                let span = source.owner.0.span(i);
                state.blocks[i] = BlockState::Ready(vec![1; span.end - span.start]);
            }
            for i in HEAD_BLOCKS..HEAD_BLOCKS + PEEK_BLOCKS {
                let span = source.owner.0.span(i);
                state.blocks[i] = BlockState::Ready(vec![2; span.end - span.start]);
                state.peeked.push(i);
            }
        }
        let mut peek = source.peek_reader();
        let after_budget = block_start(HEAD_BLOCKS + PEEK_BLOCKS) as u64;
        peek.seek(SeekFrom::Start(after_budget)).unwrap();
        let err = peek.read(&mut [0u8; 1]).unwrap_err();
        assert!(err.to_string().contains("peeked past its budget"), "{err}");
        let state = source.owner.0.state.lock().unwrap();
        assert_eq!(state.peeked.len(), PEEK_BLOCKS);
        assert!(state.demand.is_empty());
        drop(state);
        drop(peek);
        source.cancel();
    }
}
