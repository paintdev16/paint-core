//! Account- and filter-scoped Home Feed cache with generation-based stale-response
//! protection, stale-on-error retention, and bounded recently-shown history.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::HomeFeedPage;

/// Configuration for `HomeFeedCache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeFeedCacheConfig {
    pub ttl: Duration,
    pub max_entries: usize,
    pub max_recently_shown_sections: usize,
    pub max_recently_shown_tracks: usize,
}

impl Default for HomeFeedCacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(5 * 60),
            max_entries: 32,
            max_recently_shown_sections: 64,
            max_recently_shown_tracks: 200,
        }
    }
}

/// Unique cache key isolating accounts and filter chips.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HomeFeedCacheKey {
    pub account_scope: String,
    pub filter_params: Option<String>,
}

impl HomeFeedCacheKey {
    pub fn new(account_scope: impl Into<String>, filter_params: Option<&str>) -> Self {
        Self {
            account_scope: account_scope.into(),
            filter_params: filter_params
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }
    }
}

/// Token issued when starting a fetch; used to reject stale out-of-order responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeFeedRequestToken {
    key: HomeFeedCacheKey,
    generation: u64,
}

struct CachedEntry {
    page: HomeFeedPage,
    expires_at: Instant,
    generation: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<HomeFeedCacheKey, CachedEntry>,
    order: VecDeque<HomeFeedCacheKey>,
    latest_generation: HashMap<HomeFeedCacheKey, u64>,
    global_epoch: u64,
    recently_shown_sections: VecDeque<String>,
    recently_shown_tracks: VecDeque<String>,
}

/// Thread-safe cache for Home Feed pages isolated by account and filter.
pub struct HomeFeedCache {
    config: HomeFeedCacheConfig,
    state: Mutex<CacheState>,
}

impl Default for HomeFeedCache {
    fn default() -> Self {
        Self::new(HomeFeedCacheConfig::default())
    }
}

impl HomeFeedCache {
    pub fn new(config: HomeFeedCacheConfig) -> Self {
        Self {
            config,
            state: Mutex::new(CacheState::default()),
        }
    }

    /// Returns a fresh cached page if present and not expired.
    pub fn get(&self, key: &HomeFeedCacheKey, now: Instant) -> Option<HomeFeedPage> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.entries.get(key)?;
        (now < entry.expires_at).then(|| {
            let mut page = entry.page.clone();
            page.stale = false;
            page
        })
    }

    /// Returns the last valid page even if expired, marked `stale = true`, for network-error fallback.
    pub fn get_stale(&self, key: &HomeFeedCacheKey) -> Option<HomeFeedPage> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.entries.get(key)?;
        let mut page = entry.page.clone();
        page.stale = true;
        Some(page)
    }

    /// Begins a new request for `key`, superseding any older in-flight request for the same key.
    pub fn begin_request(&self, key: &HomeFeedCacheKey) -> HomeFeedRequestToken {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = state
            .global_epoch
            .checked_add(1)
            .unwrap_or(1);
        state.global_epoch = next;
        state.latest_generation.insert(key.clone(), next);
        HomeFeedRequestToken {
            key: key.clone(),
            generation: next,
        }
    }

    /// Stores `page` only if `token` is still the latest request for its key.
    /// Returns `true` if stored, `false` if discarded as stale/out-of-order.
    pub fn finish_request(
        &self,
        token: &HomeFeedRequestToken,
        page: HomeFeedPage,
        now: Instant,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = state
            .latest_generation
            .get(&token.key)
            .copied()
            .unwrap_or(0);
        if token.generation < latest || latest == 0 {
            return false;
        }
        if let Some(existing) = state.entries.get(&token.key)
            && existing.generation > token.generation
        {
            return false;
        }

        record_shown(
            &mut state.recently_shown_sections,
            page.sections.iter().map(|s| s.id.as_str()),
            self.config.max_recently_shown_sections,
        );
        record_shown(
            &mut state.recently_shown_tracks,
            page.sections
                .iter()
                .flat_map(|s| s.items.iter())
                .filter_map(|item| match &item.row.hit {
                    crate::SuggestionHit::Track(t) => Some(t.video_id.as_str()),
                    _ => None,
                }),
            self.config.max_recently_shown_tracks,
        );

        state.order.retain(|existing| existing != &token.key);
        while state.entries.len() >= self.config.max_entries {
            if let Some(oldest) = state.order.pop_front() {
                state.entries.remove(&oldest);
            } else {
                break;
            }
        }
        state.order.push_back(token.key.clone());
        state.entries.insert(
            token.key.clone(),
            CachedEntry {
                page,
                expires_at: now + self.config.ttl,
                generation: token.generation,
            },
        );
        true
    }

    /// Invalidates all entries and in-flight requests for the given account scope.
    pub fn invalidate_account(&self, account_scope: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .entries
            .retain(|key, _| key.account_scope != account_scope);
        state
            .order
            .retain(|key| key.account_scope != account_scope);
        state
            .latest_generation
            .retain(|key, _| key.account_scope != account_scope);
    }

    /// Clears the entire cache and cancels all in-flight tokens.
    pub fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.clear();
        state.order.clear();
        state.latest_generation.clear();
        state.recently_shown_sections.clear();
        state.recently_shown_tracks.clear();
    }

    pub fn recently_shown_section_ids(&self) -> HashSet<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recently_shown_sections
            .iter()
            .cloned()
            .collect()
    }

    pub fn recently_shown_track_ids(&self) -> HashSet<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recently_shown_tracks
            .iter()
            .cloned()
            .collect()
    }
}

fn record_shown<'a>(
    ring: &mut VecDeque<String>,
    ids: impl IntoIterator<Item = &'a str>,
    cap: usize,
) {
    if cap == 0 {
        return;
    }
    for id in ids {
        if id.is_empty() {
            continue;
        }
        if ring.iter().any(|existing| existing == id) {
            continue;
        }
        while ring.len() >= cap {
            ring.pop_front();
        }
        ring.push_back(id.to_owned());
    }
}
