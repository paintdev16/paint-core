mod disk;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::{RequestError, Track};
pub(crate) use disk::Disk;
use disk::Record;

type SearchKey = (String, &'static str);
pub(crate) type SearchResult = Result<Vec<Track>, RequestError>;
type LoadResult = Option<SearchResult>;

/// Limits for an individual client's in-memory catalog cache.
#[derive(Debug, Clone, Copy)]
pub struct CatalogCacheConfig {
    /// How long a successful result can be reused after insertion. Zero disables caching.
    pub ttl: Duration,
    /// Maximum number of cached search results, each keyed by query and filter.
    pub capacity: NonZeroUsize,
}

/// Cumulative activity and current occupancy of an individual client's cache.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct CatalogCacheStats {
    /// Searches served by the cache.
    pub hits: u64,
    /// Lookups whose result was absent or expired, including shared and failed requests.
    pub misses: u64,
    /// Entries removed to make room for new results.
    pub evictions: u64,
    /// Entries removed after exceeding their TTL.
    pub expirations: u64,
    /// Number of unexpired entries at the time of the snapshot.
    pub entries: usize,
    /// Disk updates that failed while the in-memory cache remained available.
    pub persistence_errors: u64,
}

struct Entry {
    record: Record,
    inserted_at: Instant,
    remaining: Duration,
}

impl Entry {
    fn matches(&self, query: &str, filter: &str) -> bool {
        self.record.query == query && self.record.filter == filter
    }

    fn is_fresh(&self, now: Instant) -> bool {
        now.duration_since(self.inserted_at) < self.remaining
    }
}

pub(crate) struct CatalogCache {
    config: CatalogCacheConfig,
    state: Mutex<CacheState>,
    disk: Option<Disk>,
}

#[derive(Default)]
struct CacheState {
    // Front is least recently used. Cache locks never cover network requests.
    entries: VecDeque<Entry>,
    pending: HashMap<SearchKey, watch::Receiver<LoadResult>>,
    generation: u64,
    stats: CatalogCacheStats,
}

impl CacheState {
    fn expire(&mut self, now: Instant) {
        let previous_len = self.entries.len();
        self.entries.retain(|entry| entry.is_fresh(now));
        self.stats.expirations += (previous_len - self.entries.len()) as u64;
    }
}

pub(crate) enum Lookup<'a> {
    Hit(Vec<Track>),
    Pending(watch::Receiver<LoadResult>),
    Load(Load<'a>),
}

pub(crate) struct Load<'a> {
    cache: &'a CatalogCache,
    key: SearchKey,
    generation: u64,
    sender: Option<watch::Sender<LoadResult>>,
}

impl Load<'_> {
    pub(crate) fn finish(mut self, result: &SearchResult) {
        if let Ok(mut state) = self.cache.state.lock()
            && self.generation == state.generation
        {
            if let Ok(tracks) = result {
                let now = Instant::now();
                state.expire(now);
                if state.entries.len() == self.cache.config.capacity.get() {
                    state.entries.pop_front();
                    state.stats.evictions += 1;
                }
                state.entries.push_back(Entry {
                    record: Record {
                        query: self.key.0.clone(),
                        filter: self.key.1.to_owned(),
                        tracks: tracks.clone(),
                        saved_at: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default(),
                    },
                    inserted_at: now,
                    remaining: self.cache.config.ttl,
                });
                if let Some(disk) = &self.cache.disk
                    && disk
                        .save(state.entries.iter().rev().map(|entry| &entry.record))
                        .is_err()
                {
                    state.stats.persistence_errors += 1;
                }
            }
            state.pending.remove(&self.key);
        }
        if let Some(sender) = self.sender.take()
            && sender.receiver_count() > 0
        {
            sender.send_replace(Some(result.clone()));
        }
    }
}

impl Drop for Load<'_> {
    fn drop(&mut self) {
        // Removing the registration before closing the channel lets a waiter take over.
        if self.sender.is_some()
            && let Ok(mut state) = self.cache.state.lock()
            && self.generation == state.generation
        {
            state.pending.remove(&self.key);
        }
    }
}

impl CatalogCache {
    pub(crate) fn new(config: CatalogCacheConfig) -> Self {
        Self {
            config,
            state: Mutex::new(CacheState::default()),
            disk: None,
        }
    }

    pub(crate) fn persistent(
        config: CatalogCacheConfig,
        disk: Disk,
        filters: [&str; 2],
    ) -> io::Result<Self> {
        let mut state = CacheState::default();
        let now = Instant::now();
        let wall_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        for record in disk.load()? {
            if state.entries.len() == config.capacity.get() {
                break;
            }
            let Some(remaining) = wall_time
                .checked_sub(record.saved_at)
                .and_then(|age| config.ttl.checked_sub(age))
            else {
                continue;
            };
            if remaining.is_zero()
                || record.query.trim().is_empty()
                || !filters.contains(&record.filter.as_str())
                || record
                    .tracks
                    .iter()
                    .any(|track| !crate::is_youtube_video_id(&track.video_id))
                || state
                    .entries
                    .iter()
                    .any(|entry| entry.matches(&record.query, &record.filter))
            {
                continue;
            }
            state.entries.push_front(Entry {
                record,
                inserted_at: now,
                remaining,
            });
        }
        Ok(Self {
            config,
            state: Mutex::new(state),
            disk: Some(disk),
        })
    }

    pub(crate) fn lookup(&self, query: &str, filter: &'static str) -> Option<Lookup<'_>> {
        let mut state = self.state.lock().ok()?;
        state.expire(Instant::now());
        let index = state
            .entries
            .iter()
            .position(|entry| entry.matches(query, filter));
        if let Some(entry) = index.and_then(|index| state.entries.remove(index)) {
            let tracks = entry.record.tracks.clone();
            state.entries.push_back(entry);
            state.stats.hits += 1;
            return Some(Lookup::Hit(tracks));
        }
        state.stats.misses += 1;
        let key = (query.to_owned(), filter);
        if let Some(receiver) = state.pending.get(&key) {
            return Some(Lookup::Pending(receiver.clone()));
        }
        let (sender, receiver) = watch::channel(None);
        state.pending.insert(key.clone(), receiver);
        Some(Lookup::Load(Load {
            cache: self,
            key,
            generation: state.generation,
            sender: Some(sender),
        }))
    }

    pub(crate) fn clear(&self) -> usize {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        state.expire(Instant::now());
        let removed = state.entries.len();
        state.entries.clear();
        state.pending.clear();
        state.generation = state.generation.wrapping_add(1);
        if let Some(disk) = &self.disk
            && disk.clear().is_err()
        {
            state.stats.persistence_errors += 1;
        }
        removed
    }

    pub(crate) fn stats(&self) -> Option<CatalogCacheStats> {
        let mut state = self.state.lock().ok()?;
        state.expire(Instant::now());
        Some(CatalogCacheStats {
            entries: state.entries.len(),
            ..state.stats
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_at_the_configured_ttl() {
        let started = Instant::now();
        let ttl = Duration::from_secs(5);
        let cache = CatalogCache::new(CatalogCacheConfig {
            ttl,
            capacity: NonZeroUsize::MIN,
        });
        cache.state.lock().unwrap().entries.push_back(Entry {
            record: Record {
                query: "Pégate Más".into(),
                filter: "audio".into(),
                tracks: Vec::new(),
                saved_at: Duration::ZERO,
            },
            inserted_at: started - ttl,
            remaining: ttl,
        });

        assert_eq!(cache.stats().unwrap().entries, 0);
        assert!(matches!(
            cache.lookup("Pégate Más", "audio"),
            Some(Lookup::Load(_))
        ));
        let stats = cache.stats().unwrap();
        assert_eq!(stats.expirations, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn clear_blocks_insertion_from_a_request_already_in_progress() {
        let cache = CatalogCache::new(CatalogCacheConfig {
            ttl: Duration::from_secs(60),
            capacity: NonZeroUsize::MIN,
        });
        let Some(Lookup::Load(before_clear)) = cache.lookup("Pégate Más", "audio") else {
            panic!("expected a cache miss");
        };
        assert_eq!(cache.clear(), 0);
        let Some(Lookup::Load(after_clear)) = cache.lookup("Pégate Más", "audio") else {
            panic!("expected a cache miss after clearing");
        };
        before_clear.finish(&Ok(Vec::new()));
        assert!(matches!(
            cache.lookup("Pégate Más", "audio"),
            Some(Lookup::Pending(_))
        ));
        after_clear.finish(&Ok(Vec::new()));

        assert!(matches!(
            cache.lookup("Pégate Más", "audio"),
            Some(Lookup::Hit(_))
        ));
        assert_eq!(cache.stats().unwrap().evictions, 0);
    }

    #[tokio::test]
    async fn cancelling_the_leading_load_releases_waiting_searches() {
        let cache = CatalogCache::new(CatalogCacheConfig {
            ttl: Duration::from_secs(60),
            capacity: NonZeroUsize::MIN,
        });
        let Some(Lookup::Load(load)) = cache.lookup("Pégate Más", "audio") else {
            panic!("expected an initial load");
        };
        let Some(Lookup::Pending(mut waiter)) = cache.lookup("Pégate Más", "audio") else {
            panic!("expected to wait for the initial load");
        };
        drop(load);
        assert!(waiter.has_changed().is_err());
        assert!(matches!(
            cache.lookup("Pégate Más", "audio"),
            Some(Lookup::Load(_))
        ));
        assert!(waiter.changed().await.is_err());
    }
}
