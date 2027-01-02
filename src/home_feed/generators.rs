//! Local Home Feed section generators: Forgotten Favorites, Quick Picks, and Local Mixes.
//!
//! Generators operate strictly on real listening history, favorites, and catalog
//! tracks supplied by the caller. They never fabricate dates, stats, or tracks.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::classifier::normalize_match_text;
use super::{
    HomeFeedItem, HomeFeedSection, HomeSectionKind, HomeSectionPresentation, HomeSectionProvenance,
};
use crate::{CatalogRow, ListeningEvent, SuggestionHit, Track, TrackThumbnail};

const SECONDS_PER_DAY: u64 = 86_400;

/// Configuration for the local Forgotten Favorites generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgottenFavoritesConfig {
    /// Minimum days since last playback (default: 90 days, matching YouTube Music's criterion).
    pub min_age_days: u64,
    /// Minimum number of valid candidates required before emitting the section.
    pub min_candidates: usize,
    /// Maximum items in the emitted section.
    pub max_items: usize,
    /// Maximum tracks allowed from the same primary artist.
    pub max_per_artist: usize,
}

impl Default for ForgottenFavoritesConfig {
    fn default() -> Self {
        Self {
            min_age_days: 90,
            min_candidates: 4,
            max_items: 20,
            max_per_artist: 2,
        }
    }
}

/// Configuration for the local Quick Picks generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickPicksConfig {
    pub min_candidates: usize,
    pub max_items: usize,
    pub max_per_artist: usize,
}

impl Default for QuickPicksConfig {
    fn default() -> Self {
        Self {
            min_candidates: 4,
            max_items: 16,
            max_per_artist: 2,
        }
    }
}

/// Configuration for coherent local mixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMixConfig {
    pub min_tracks_per_mix: usize,
    pub max_tracks_per_mix: usize,
    pub max_mixes: usize,
}

impl Default for LocalMixConfig {
    fn default() -> Self {
        Self {
            min_tracks_per_mix: 4,
            max_tracks_per_mix: 15,
            max_mixes: 4,
        }
    }
}

struct TrackStats {
    play_count: u64,
    total_seconds: u64,
    last_played_unix: u64,
    title: Option<String>,
    artists: Vec<String>,
}

/// Builds a local `ForgottenFavorites` section strictly from real dated listening events
/// and optional catalog/favorite context. Returns `None` if fewer than `config.min_candidates`
/// valid candidates exist.
pub fn build_forgotten_favorites(
    events: &[ListeningEvent],
    catalog_tracks: &[Track],
    favorite_ids: &HashSet<String>,
    current_video_id: Option<&str>,
    now_unix: u64,
    config: &ForgottenFavoritesConfig,
) -> Option<HomeFeedSection> {
    if events.is_empty() || now_unix == 0 {
        return None;
    }
    let min_age_secs = config.min_age_days.saturating_mul(SECONDS_PER_DAY);
    let catalog_by_id: HashMap<&str, &Track> = catalog_tracks
        .iter()
        .map(|track| (track.video_id.as_str(), track))
        .collect();

    let mut track_stats: HashMap<&str, TrackStats> = HashMap::new();
    let mut artist_affinity: HashMap<String, u64> = HashMap::new();

    for event in events {
        // Never invent dates: ignore events without a real timestamp.
        if event.played_at_unix == 0 || event.played_at_unix > now_unix {
            continue;
        }
        let entry = track_stats
            .entry(event.video_id.as_str())
            .or_insert_with(|| TrackStats {
                play_count: 0,
                total_seconds: 0,
                last_played_unix: 0,
                title: None,
                artists: Vec::new(),
            });
        entry.play_count += 1;
        entry.total_seconds = entry
            .total_seconds
            .saturating_add(u64::from(event.listened_seconds));
        if event.played_at_unix > entry.last_played_unix {
            entry.last_played_unix = event.played_at_unix;
        }
        if entry.title.is_none() && event.title.is_some() {
            entry.title = event.title.clone();
        }
        if entry.artists.is_empty() && !event.artists.is_empty() {
            entry.artists = event.artists.clone();
        }
        for artist in &event.artists {
            let norm = normalize_match_text(artist);
            if !norm.is_empty() {
                *artist_affinity.entry(norm).or_default() += 1;
            }
        }
    }

    struct ScoredCandidate {
        track: Track,
        score: u64,
        primary_artist_key: String,
        edition_key: String,
    }

    let mut candidates = Vec::new();
    for (video_id, stats) in track_stats {
        if current_video_id == Some(video_id) {
            continue;
        }
        let age_secs = now_unix.saturating_sub(stats.last_played_unix);
        if age_secs < min_age_secs {
            continue;
        }
        let track = if let Some(known) = catalog_by_id.get(video_id) {
            (*known).clone()
        } else {
            let Some(title) = stats.title.clone().filter(|t| !t.trim().is_empty()) else {
                continue;
            };
            Track {
                video_id: video_id.to_owned(),
                title,
                artists: stats.artists.clone(),
                album_title: None,
                duration_seconds: None,
                thumbnails: Vec::new(),
                suggestion_details: None,
            }
        };

        let is_favorite = favorite_ids.contains(video_id);
        let primary_artist_key = primary_artist_key(&track);
        let affinity_score = artist_affinity
            .get(&primary_artist_key)
            .copied()
            .unwrap_or(0);
        let days_ago = age_secs / SECONDS_PER_DAY;
        let age_bonus = days_ago.min(365) / 10;
        let favorite_bonus = if is_favorite { 50 } else { 0 };
        let listen_bonus = (stats.total_seconds / 60).min(120);
        let score =
            favorite_bonus + stats.play_count * 10 + affinity_score * 3 + listen_bonus + age_bonus;
        let edition_key = edition_dedup_key(&track);
        candidates.push(ScoredCandidate {
            track,
            score,
            primary_artist_key,
            edition_key,
        });
    }

    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.track.video_id.cmp(&b.track.video_id))
    });

    let mut seen_ids = HashSet::new();
    let mut seen_editions = HashSet::new();
    let mut artist_counts: HashMap<String, usize> = HashMap::new();
    let mut items = Vec::new();

    for candidate in candidates {
        if items.len() >= config.max_items {
            break;
        }
        if !seen_ids.insert(candidate.track.video_id.clone()) {
            continue;
        }
        if !candidate.edition_key.is_empty() && !seen_editions.insert(candidate.edition_key) {
            continue;
        }
        if !candidate.primary_artist_key.is_empty() {
            let count = artist_counts
                .entry(candidate.primary_artist_key.clone())
                .or_default();
            if *count >= config.max_per_artist {
                continue;
            }
            *count += 1;
        }
        items.push(track_to_home_item(candidate.track, None, true));
    }

    if items.len() < config.min_candidates {
        return None;
    }

    let thumbnail = items.iter().find_map(|item| match &item.row.hit {
        SuggestionHit::Track(t) => t.thumbnails.first().cloned(),
        _ => None,
    });

    Some(HomeFeedSection {
        id: "local:forgotten_favorites".to_owned(),
        title: Some("Forgotten Favorites".to_owned()),
        subtitle: Some("Rediscover tracks you haven't played in a while".to_owned()),
        thumbnail,
        own: true,
        kind: HomeSectionKind::ForgottenFavorites,
        presentation: HomeSectionPresentation::MultiRowHorizontalList,
        items_per_column: Some(4),
        navigation: None,
        provenance: HomeSectionProvenance::LocalGenerated,
        raw_renderer: None,
        items,
    })
}

/// Builds a local `QuickPicks` section blending favorites, history, frequent artists,
/// and related discovery tracks with artist diversity and optional exclusion of recently shown IDs.
pub fn build_quick_picks(
    history_tracks: &[Track],
    favorite_tracks: &[Track],
    related_tracks: &[Track],
    recently_shown_ids: &HashSet<String>,
    current_video_id: Option<&str>,
    config: &QuickPicksConfig,
) -> Option<HomeFeedSection> {
    let mut artist_freq: HashMap<String, u64> = HashMap::new();
    for track in history_tracks.iter().chain(favorite_tracks.iter()) {
        let key = primary_artist_key(track);
        if !key.is_empty() {
            *artist_freq.entry(key).or_default() += 1;
        }
    }

    struct PickCandidate {
        track: Track,
        score: u64,
        artist_key: String,
        edition_key: String,
    }

    let mut by_id: HashMap<String, PickCandidate> = HashMap::new();
    let add_pool =
        |pool: &[Track], base_score: u64, target: &mut HashMap<String, PickCandidate>| {
            for (idx, track) in pool.iter().enumerate() {
                if current_video_id == Some(track.video_id.as_str()) {
                    continue;
                }
                let artist_key = primary_artist_key(track);
                let affinity = artist_freq.get(&artist_key).copied().unwrap_or(0) * 4;
                let recency = 15u64.saturating_sub(idx as u64);
                let shown_penalty = if recently_shown_ids.contains(&track.video_id) {
                    20
                } else {
                    0
                };
                let score = (base_score + affinity + recency).saturating_sub(shown_penalty);
                let entry = target
                    .entry(track.video_id.clone())
                    .or_insert_with(|| PickCandidate {
                        track: track.clone(),
                        score,
                        artist_key: artist_key.clone(),
                        edition_key: edition_dedup_key(track),
                    });
                if score > entry.score {
                    entry.score = score;
                }
            }
        };

    add_pool(favorite_tracks, 45, &mut by_id);
    add_pool(history_tracks, 35, &mut by_id);
    add_pool(related_tracks, 30, &mut by_id);

    let mut candidates: Vec<_> = by_id.into_values().collect();
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.track.video_id.cmp(&b.track.video_id))
    });

    let mut seen_editions = HashSet::new();
    let mut artist_counts: HashMap<String, usize> = HashMap::new();
    let mut items = Vec::new();
    for candidate in candidates {
        if items.len() >= config.max_items {
            break;
        }
        if !candidate.edition_key.is_empty() && !seen_editions.insert(candidate.edition_key) {
            continue;
        }
        if !candidate.artist_key.is_empty() {
            let count = artist_counts.entry(candidate.artist_key).or_default();
            if *count >= config.max_per_artist {
                continue;
            }
            *count += 1;
        }
        items.push(track_to_home_item(candidate.track, None, true));
    }

    if items.len() < config.min_candidates {
        return None;
    }

    Some(HomeFeedSection {
        id: "local:quick_picks".to_owned(),
        title: Some("Quick Picks".to_owned()),
        subtitle: Some("Start radio from a song".to_owned()),
        thumbnail: None,
        own: true,
        kind: HomeSectionKind::QuickPicks,
        presentation: HomeSectionPresentation::MultiRowHorizontalList,
        items_per_column: Some(4),
        navigation: None,
        provenance: HomeSectionProvenance::LocalGenerated,
        raw_renderer: None,
        items,
    })
}

/// Builds coherent local mixes grouped strictly by shared artist affinity,
/// clearly tagged as `HomeSectionProvenance::LocalGenerated` and independent of general picks.
pub fn build_local_mixes(
    known_tracks: &[Track],
    related_tracks: &[Track],
    current_video_id: Option<&str>,
    config: &LocalMixConfig,
) -> Vec<HomeFeedSection> {
    if known_tracks.is_empty() {
        return Vec::new();
    }

    let mut by_artist: BTreeMap<String, (String, Vec<Track>)> = BTreeMap::new();
    for track in known_tracks {
        let Some(artist) = track.artists.first().filter(|a| !a.trim().is_empty()) else {
            continue;
        };
        let key = normalize_match_text(artist);
        if key.is_empty() {
            continue;
        }
        by_artist
            .entry(key)
            .or_insert_with(|| (artist.clone(), Vec::new()))
            .1
            .push(track.clone());
    }

    let mut related_by_artist: HashMap<String, Vec<Track>> = HashMap::new();
    for track in related_tracks {
        for artist in &track.artists {
            let key = normalize_match_text(artist);
            if !key.is_empty() {
                related_by_artist
                    .entry(key)
                    .or_default()
                    .push(track.clone());
            }
        }
    }

    let mut groups: Vec<_> = by_artist.into_iter().collect();
    groups.sort_by(|a, b| b.1.1.len().cmp(&a.1.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut mixes = Vec::new();
    for (idx, (artist_key, (display_artist, known))) in groups.into_iter().enumerate() {
        if mixes.len() >= config.max_mixes {
            break;
        }
        let mut seen_ids = HashSet::new();
        let mut seen_editions = HashSet::new();
        let mut tracks = Vec::new();

        for track in known.into_iter().chain(
            related_by_artist
                .get(&artist_key)
                .into_iter()
                .flatten()
                .cloned(),
        ) {
            if tracks.len() >= config.max_tracks_per_mix {
                break;
            }
            if !seen_ids.insert(track.video_id.clone()) {
                continue;
            }
            let edition = edition_dedup_key(&track);
            if !edition.is_empty() && !seen_editions.insert(edition) {
                continue;
            }
            tracks.push(track);
        }

        if tracks.len() < config.min_tracks_per_mix {
            continue;
        }

        // Prefer a cover image from a track other than the currently playing track.
        let thumbnail: Option<TrackThumbnail> = tracks
            .iter()
            .find(|t| current_video_id != Some(t.video_id.as_str()) && !t.thumbnails.is_empty())
            .or_else(|| tracks.iter().find(|t| !t.thumbnails.is_empty()))
            .and_then(|t| t.thumbnails.first().cloned());

        let items = tracks
            .into_iter()
            .map(|track| track_to_home_item(track, None, true))
            .collect();

        mixes.push(HomeFeedSection {
            id: format!("local:mix:{artist_key}"),
            title: Some(format!("{display_artist} Mix")),
            subtitle: Some(format!(
                "Local mix built from your listening affinity with {display_artist}"
            )),
            thumbnail,
            own: true,
            kind: HomeSectionKind::MyMix((idx as u8).saturating_add(1)),
            presentation: HomeSectionPresentation::HorizontalCarousel,
            items_per_column: None,
            navigation: None,
            provenance: HomeSectionProvenance::LocalGenerated,
            raw_renderer: None,
            items,
        });
    }

    mixes
}

fn track_to_home_item(
    track: Track,
    subtitle: Option<String>,
    radio_available: bool,
) -> HomeFeedItem {
    let subtitle = subtitle.or_else(|| {
        if track.artists.is_empty() {
            track.album_title.clone()
        } else {
            Some(track.artists.join(", "))
        }
    });
    HomeFeedItem {
        row: CatalogRow {
            hit: SuggestionHit::Track(track),
            subtitle,
            credits_browse_id: None,
        },
        radio_available,
    }
}

fn primary_artist_key(track: &Track) -> String {
    track
        .artists
        .first()
        .map(|artist| normalize_match_text(artist))
        .unwrap_or_default()
}

/// Normalizes `(title, primary_artist)` and strips common edition suffixes so duplicate
/// uploads/remasters of the same song can be deduplicated when reliably identifiable.
pub(crate) fn edition_dedup_key(track: &Track) -> String {
    let mut title = normalize_match_text(&track.title);
    for suffix in [
        "official audio",
        "official video",
        "official music video",
        "audio oficial",
        "video oficial",
        "lyric video",
        "lyrics",
        "letra",
        "remastered",
        "remasterizado",
        "hd",
    ] {
        if let Some(stripped) = title.strip_suffix(suffix) {
            title = stripped.trim().to_owned();
        }
    }
    let artist = primary_artist_key(track);
    if title.is_empty() {
        return String::new();
    }
    if artist.is_empty() {
        title
    } else {
        format!("{title}::{artist}")
    }
}

/// Configuration for the semi-persistent local Speed Dial pool (~27 items / 3 pages of 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedDialPoolConfig {
    pub target_size: usize,
    pub page_size: usize,
    pub history_quota: usize,
    pub collection_quota: usize,
    pub related_quota: usize,
    pub max_per_artist_per_page: usize,
    pub min_replace: usize,
    pub max_replace: usize,
}

impl Default for SpeedDialPoolConfig {
    fn default() -> Self {
        Self {
            target_size: 27,
            page_size: 9,
            history_quota: 15,
            collection_quota: 6,
            related_quota: 6,
            max_per_artist_per_page: 2,
            min_replace: 6,
            max_replace: 9,
        }
    }
}

/// Dynamic runtime state passed to `build_speed_dial_pool_with_state`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpeedDialPoolState<'a> {
    /// Recently evicted catalog IDs kept on cooldown so they do not immediately bounce back.
    pub cooldown_ids: &'a [String],
    /// User-pinned catalog IDs anchored at the front and never evicted during rotation.
    pub pinned_ids: &'a [String],
}

/// Builds a semi-persistent `SpeedDial` pool strictly from real user history, user
/// collections/mixes, and related tracks.
pub fn build_speed_dial_pool(
    history_tracks: &[Track],
    history_events: &[ListeningEvent],
    user_collections: &[CatalogRow],
    related_tracks: &[Track],
    previous_pool_ids: &[String],
    seed: u64,
    config: &SpeedDialPoolConfig,
) -> Option<HomeFeedSection> {
    build_speed_dial_pool_with_state(
        history_tracks,
        history_events,
        user_collections,
        related_tracks,
        previous_pool_ids,
        seed,
        SpeedDialPoolState::default(),
        config,
    )
}

/// Builds a semi-persistent `SpeedDial` pool with cooldown protection and pinned items.
///
/// - Deduplicates by real catalog ID (`hit.dedup_key()`), never by normalized title, so
///   distinct versions or remixes remain intact.
/// - Anchors `state.pinned_ids` at the front of page 1 and never evicts them.
/// - When `previous_pool_ids` is non-empty and `seed > 0`, replaces `min_replace..=max_replace`
///   unpinned slots (preferring candidates outside `state.cooldown_ids`) and deterministically
///   shuffles unpinned positions across pages so surviving tiles move to new cells.
/// - Enforces artist diversity per block of `config.page_size` (9) when alternatives exist.
/// - Returns `None` when there is no real user history (never invents data or substitutes
///   public catalog items as user history).
#[allow(clippy::too_many_arguments)]
pub fn build_speed_dial_pool_with_state(
    history_tracks: &[Track],
    history_events: &[ListeningEvent],
    user_collections: &[CatalogRow],
    related_tracks: &[Track],
    previous_pool_ids: &[String],
    seed: u64,
    state: SpeedDialPoolState<'_>,
    config: &SpeedDialPoolConfig,
) -> Option<HomeFeedSection> {
    if history_tracks.is_empty() && history_events.is_empty() {
        return None;
    }

    // Score history by frequency + recency from real events and list position.
    let mut freq_by_id: HashMap<String, u64> = HashMap::new();
    let mut last_played_by_id: HashMap<String, u64> = HashMap::new();
    let mut event_tracks: HashMap<String, Track> = HashMap::new();
    for event in history_events {
        *freq_by_id.entry(event.video_id.clone()).or_default() += 1;
        let last = last_played_by_id.entry(event.video_id.clone()).or_default();
        if event.played_at_unix > *last {
            *last = event.played_at_unix;
        }
        if let Some(title) = event.title.as_deref().filter(|t| !t.trim().is_empty()) {
            event_tracks
                .entry(event.video_id.clone())
                .or_insert_with(|| Track {
                    video_id: event.video_id.clone(),
                    title: title.to_owned(),
                    artists: event.artists.clone(),
                    album_title: None,
                    duration_seconds: None,
                    thumbnails: Vec::new(),
                    suggestion_details: None,
                });
        }
    }

    let mut history_map: HashMap<String, (u64, Track)> = HashMap::new();
    for (idx, track) in history_tracks.iter().enumerate() {
        let freq = freq_by_id.get(&track.video_id).copied().unwrap_or(1);
        let recency_rank = history_tracks.len().saturating_sub(idx) as u64;
        let ts_bonus = last_played_by_id.get(&track.video_id).copied().unwrap_or(0) / 86_400;
        let score = freq.saturating_mul(20) + recency_rank + ts_bonus.min(500);
        history_map
            .entry(track.video_id.clone())
            .and_modify(|(existing, _)| *existing = (*existing).max(score))
            .or_insert_with(|| (score, track.clone()));
    }
    for (id, track) in event_tracks {
        if history_map.contains_key(&id) {
            continue;
        }
        let freq = freq_by_id.get(&id).copied().unwrap_or(1);
        let ts_bonus = last_played_by_id.get(&id).copied().unwrap_or(0) / 86_400;
        let score = freq.saturating_mul(20) + ts_bonus.min(500);
        history_map.insert(id, (score, track));
    }

    if history_map.is_empty() {
        return None;
    }

    let mut ranked_history: Vec<(u64, Track)> = history_map.into_values().collect();
    ranked_history.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.video_id.cmp(&b.1.video_id)));

    // Gather deduplicated candidate pool keyed by real (kind, id) — never by title.
    let mut seen_keys: HashSet<(u8, String)> = HashSet::new();
    let mut ordered_candidates: Vec<(String, HomeFeedItem, String)> = Vec::new();
    let mut push_item = |item: HomeFeedItem, quota_left: &mut usize| -> bool {
        if *quota_left == 0 {
            return false;
        }
        let (kind, id) = item.row.hit.dedup_key();
        let id_owned = id.to_owned();
        if id_owned.is_empty() || !seen_keys.insert((kind, id_owned.clone())) {
            return false;
        }
        let artist_key = match &item.row.hit {
            SuggestionHit::Track(t) => primary_artist_key(t),
            SuggestionHit::Artist { title, .. } => normalize_match_text(title),
            _ => String::new(),
        };
        ordered_candidates.push((id_owned, item, artist_key));
        *quota_left -= 1;
        true
    };

    let mut h_quota = config.history_quota;
    let mut c_quota = config.collection_quota;
    let mut r_quota = config.related_quota;

    let mut overflow_history: Vec<HomeFeedItem> = Vec::new();
    for (_, track) in ranked_history {
        let item = track_to_home_item(track, None, true);
        if !push_item(item.clone(), &mut h_quota) {
            overflow_history.push(item);
        }
    }
    let mut overflow_collections: Vec<HomeFeedItem> = Vec::new();
    for row in user_collections {
        let item = HomeFeedItem::from(row);
        if !push_item(item.clone(), &mut c_quota) {
            overflow_collections.push(item);
        }
    }
    let mut overflow_related: Vec<HomeFeedItem> = Vec::new();
    for track in related_tracks {
        let item = track_to_home_item(track.clone(), None, true);
        if !push_item(item.clone(), &mut r_quota) {
            overflow_related.push(item);
        }
    }

    // Build full alternate pool so semi-persistent refreshes can swap 6..=9 fresh slots.
    let mut backup_pool: Vec<(String, HomeFeedItem, String)> = Vec::new();
    for item in overflow_history
        .into_iter()
        .chain(overflow_collections)
        .chain(overflow_related)
    {
        let (kind, id) = item.row.hit.dedup_key();
        let id_owned = id.to_owned();
        if id_owned.is_empty() || !seen_keys.insert((kind, id_owned.clone())) {
            continue;
        }
        let artist_key = match &item.row.hit {
            SuggestionHit::Track(t) => primary_artist_key(t),
            SuggestionHit::Artist { title, .. } => normalize_match_text(title),
            _ => String::new(),
        };
        backup_pool.push((id_owned, item, artist_key));
    }

    let target = config.target_size.max(1);
    let mut full_order: Vec<(String, HomeFeedItem, String)> = ordered_candidates;
    full_order.extend(backup_pool);

    // Extract pinned entries first so they stay anchored at the front and are never evicted.
    let pinned_set: HashSet<&str> = state.pinned_ids.iter().map(String::as_str).collect();
    let mut pinned_map: HashMap<String, (String, HomeFeedItem, String)> = HashMap::new();
    let mut unpinned_pool: Vec<(String, HomeFeedItem, String)> =
        Vec::with_capacity(full_order.len());
    for entry in full_order {
        if pinned_set.contains(entry.0.as_str()) {
            pinned_map.entry(entry.0.clone()).or_insert(entry);
        } else {
            unpinned_pool.push(entry);
        }
    }
    let mut pinned_entries: Vec<(String, HomeFeedItem, String)> = Vec::new();
    for pin_id in state.pinned_ids {
        if let Some(entry) = pinned_map.remove(pin_id) {
            pinned_entries.push(entry);
        }
        if pinned_entries.len() >= target {
            break;
        }
    }

    let unpinned_target = target.saturating_sub(pinned_entries.len());
    let mut unpinned_selected: Vec<(String, HomeFeedItem, String)> = if unpinned_target == 0 {
        Vec::new()
    } else if !previous_pool_ids.is_empty() && seed > 0 {
        let mut by_id: HashMap<String, (String, HomeFeedItem, String)> = unpinned_pool
            .into_iter()
            .map(|entry| (entry.0.clone(), entry))
            .collect();
        let mut kept: Vec<(String, HomeFeedItem, String)> = Vec::new();
        for prev_id in previous_pool_ids {
            if let Some(entry) = by_id.remove(prev_id) {
                kept.push(entry);
            }
            if kept.len() >= unpinned_target {
                break;
            }
        }
        let cooldown_set: HashSet<&str> = state.cooldown_ids.iter().map(String::as_str).collect();
        let mut preferred_fresh: Vec<(String, HomeFeedItem, String)> = Vec::new();
        let mut cooldown_fresh: Vec<(String, HomeFeedItem, String)> = Vec::new();
        for entry in by_id.into_values() {
            if cooldown_set.contains(entry.0.as_str()) {
                cooldown_fresh.push(entry);
            } else {
                preferred_fresh.push(entry);
            }
        }
        preferred_fresh.sort_by(|a, b| a.0.cmp(&b.0));
        cooldown_fresh.sort_by(|a, b| a.0.cmp(&b.0));

        let mut rng = seed ^ 0x9e37_79b9_7f4a_7c15;
        let next = |state: &mut u64| -> u64 {
            let mut x = *state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *state = x;
            x
        };
        let available_fresh = preferred_fresh.len() + cooldown_fresh.len();
        let span = config.max_replace.saturating_sub(config.min_replace) + 1;
        let replace_count = (config.min_replace + (next(&mut rng) as usize % span))
            .min(available_fresh)
            .min(kept.len());

        // Replace distinct slots deterministically, avoiding recently evicted items when possible.
        let mut slot_indices: Vec<usize> = (0..kept.len()).collect();
        for i in (1..slot_indices.len()).rev() {
            let j = (next(&mut rng) as usize) % (i + 1);
            slot_indices.swap(i, j);
        }
        for slot in slot_indices.into_iter().take(replace_count) {
            let replacement = if !preferred_fresh.is_empty() {
                let pick = (next(&mut rng) as usize) % preferred_fresh.len();
                preferred_fresh.remove(pick)
            } else {
                let pick = (next(&mut rng) as usize) % cooldown_fresh.len();
                cooldown_fresh.remove(pick)
            };
            kept[slot] = replacement;
        }
        while kept.len() < unpinned_target {
            if !preferred_fresh.is_empty() {
                let pick = (next(&mut rng) as usize) % preferred_fresh.len();
                kept.push(preferred_fresh.remove(pick));
            } else if !cooldown_fresh.is_empty() {
                let pick = (next(&mut rng) as usize) % cooldown_fresh.len();
                kept.push(cooldown_fresh.remove(pick));
            } else {
                break;
            }
        }
        // Deterministically permute unpinned tiles across all 3 pages like YouTube Music.
        for i in (1..kept.len()).rev() {
            let j = (next(&mut rng) as usize) % (i + 1);
            kept.swap(i, j);
        }
        kept
    } else {
        unpinned_pool.truncate(unpinned_target);
        unpinned_pool
    };

    // Enforce artist diversity per block of `config.page_size` (9) while keeping pinned tiles first.
    let page_size = config.page_size.max(1);
    let max_per_artist = config.max_per_artist_per_page.max(1);
    let mut final_items: Vec<HomeFeedItem> =
        Vec::with_capacity(pinned_entries.len() + unpinned_selected.len());
    let mut remaining_pinned = std::mem::take(&mut pinned_entries);
    let mut remaining_unpinned = std::mem::take(&mut unpinned_selected);

    while !remaining_pinned.is_empty() || !remaining_unpinned.is_empty() {
        let mut page_artists: HashMap<String, usize> = HashMap::new();
        let mut page_count = 0usize;

        while page_count < page_size && !remaining_pinned.is_empty() {
            let entry = remaining_pinned.remove(0);
            if !entry.2.is_empty() {
                *page_artists.entry(entry.2.clone()).or_default() += 1;
            }
            final_items.push(entry.1);
            page_count += 1;
        }

        let mut deferred = Vec::new();
        for entry in remaining_unpinned {
            if page_count >= page_size {
                deferred.push(entry);
                continue;
            }
            let artist = &entry.2;
            if !artist.is_empty()
                && page_artists.get(artist).copied().unwrap_or(0) >= max_per_artist
            {
                deferred.push(entry);
                continue;
            }
            if !artist.is_empty() {
                *page_artists.entry(artist.clone()).or_default() += 1;
            }
            final_items.push(entry.1);
            page_count += 1;
        }
        // Backfill if diversity rules left a page short so no selected items are dropped.
        if page_count < page_size && !deferred.is_empty() {
            let take = (page_size - page_count).min(deferred.len());
            for entry in deferred.drain(..take) {
                final_items.push(entry.1);
            }
        }
        remaining_unpinned = deferred;
    }

    if final_items.is_empty() {
        return None;
    }

    Some(HomeFeedSection {
        id: "local:speed_dial".to_owned(),
        title: Some("Speed dial".to_owned()),
        subtitle: None,
        thumbnail: None,
        own: true,
        kind: HomeSectionKind::SpeedDial,
        presentation: HomeSectionPresentation::MultiRowHorizontalList,
        items_per_column: Some(3),
        navigation: None,
        provenance: HomeSectionProvenance::LocalGenerated,
        raw_renderer: None,
        items: final_items,
    })
}
