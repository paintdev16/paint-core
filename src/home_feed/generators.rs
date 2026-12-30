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
        let score = favorite_bonus + stats.play_count * 10 + affinity_score * 3 + listen_bonus + age_bonus;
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

    let thumbnail = items
        .iter()
        .find_map(|item| match &item.row.hit {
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
    let add_pool = |pool: &[Track], base_score: u64, target: &mut HashMap<String, PickCandidate>| {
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
                related_by_artist.entry(key).or_default().push(track.clone());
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
