//! Optional deterministic composition and rotation for the Home Feed.

use std::collections::HashSet;

use super::{HomeCompositionMode, HomeFeedPage, HomeFeedSection, HomeSectionKind};
use crate::SuggestionHit;

/// Time-of-day signal used to gently favor fitting sections in personalized mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeOfDayBucket {
    Morning,
    Afternoon,
    Evening,
    Night,
}

impl TimeOfDayBucket {
    pub fn from_hour(hour: u8) -> Self {
        match hour % 24 {
            5..=11 => Self::Morning,
            12..=17 => Self::Afternoon,
            18..=21 => Self::Evening,
            _ => Self::Night,
        }
    }
}

/// Configuration controlling personalized Home Feed composition and rotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeRotationConfig {
    pub mode: HomeCompositionMode,
    /// Deterministic seed so tests and refreshes can reproduce or advance rotation.
    pub seed: u64,
    /// Optional hour of day (0..=23).
    pub hour_of_day: Option<u8>,
    /// Maximum number of sections to include in the composed output.
    pub max_sections: usize,
    /// Maximum times a single track video_id may appear across different sections.
    pub max_track_repeats: usize,
}

impl Default for HomeRotationConfig {
    fn default() -> Self {
        Self {
            mode: HomeCompositionMode::Original,
            seed: 0,
            hour_of_day: None,
            max_sections: 24,
            max_track_repeats: 2,
        }
    }
}

/// Composes a `HomeFeedPage` according to `config.mode`.
///
/// - `Original`: preserves exact official sections and order untouched.
/// - `Personalized`:
///   - On initial load (`config.seed == 0`), preserves YouTube Music's official section
///     and internal item ordering without `rotate_left`, random jitter, or destructive
///     trimming, appending eligible non-duplicate local sections.
///   - On explicit refreshes (`config.seed > 0`), applies deterministic rotation and
///     cross-section deduplication while protecting key sections from item trimming.
pub fn compose_home_feed(
    official: &HomeFeedPage,
    local_sections: Vec<HomeFeedSection>,
    previously_shown_section_ids: &HashSet<String>,
    config: &HomeRotationConfig,
) -> HomeFeedPage {
    if config.mode == HomeCompositionMode::Original {
        let mut page = official.clone();
        page.composition_mode = HomeCompositionMode::Original;
        if !page
            .sections
            .iter()
            .any(|s| s.kind == HomeSectionKind::SpeedDial)
            && let Some(speed_dial) = local_sections
                .into_iter()
                .find(|s| s.kind == HomeSectionKind::SpeedDial && !s.items.is_empty())
        {
            page.sections.insert(0, speed_dial);
        }
        return page;
    }

    let mut pool = official.sections.clone();
    let existing_ids: HashSet<String> = pool.iter().map(|s| s.id.clone()).collect();
    let has_official_speed_dial = pool.iter().any(|s| s.kind == HomeSectionKind::SpeedDial);
    let mut local_speed_dial: Option<HomeFeedSection> = None;
    for local in local_sections {
        if !existing_ids.contains(&local.id) && !local.items.is_empty() {
            if !has_official_speed_dial
                && local.kind == HomeSectionKind::SpeedDial
                && local_speed_dial.is_none()
            {
                local_speed_dial = Some(local);
            } else {
                pool.push(local);
            }
        }
    }
    if let Some(speed_dial) = local_speed_dial {
        pool.insert(0, speed_dial);
    }

    // Initial Personalized load (seed == 0): preserve exact official hierarchy, item order,
    // and full contents without rotate_left, jitter, or track trimming.
    if config.seed == 0 {
        pool.truncate(config.max_sections);
        return HomeFeedPage {
            chips: official.chips.clone(),
            sections: pool,
            continuation: official.continuation.clone(),
            composition_mode: HomeCompositionMode::Personalized,
            stale: official.stale,
        };
    }

    let time_bucket = config.hour_of_day.map(TimeOfDayBucket::from_hour);
    let mut rng = Xorshift64::new(config.seed);

    let mut speed_dial_section: Option<HomeFeedSection> = None;
    let mut others = Vec::new();
    for (original_index, mut section) in pool.into_iter().enumerate() {
        if section.kind == HomeSectionKind::SpeedDial && speed_dial_section.is_none() {
            // Keep SpeedDial anchored at index 0 and rotate its internal pool partially
            // without losing items or forcing the currently playing track into it.
            rotate_speed_dial_items(&mut section.items, &mut rng);
            speed_dial_section = Some(section);
            continue;
        }
        let base = section_priority(&section.kind, time_bucket);
        let rotation_jitter = (rng.next_u64() % 25) as i64;
        let novelty_bonus = if previously_shown_section_ids.contains(&section.id) {
            -12
        } else {
            10
        };
        // Gently shift opening cards inside multi-item sections on explicit refresh
        // without losing items or performing a destructive shuffle.
        if section.items.len() > 3 {
            let len = section.items.len();
            let max_shift = len.min(3);
            let shift = 1 + ((rng.next_u64() as usize) % max_shift);
            section.items.rotate_left(shift % len);
        }
        let score = base + novelty_bonus + rotation_jitter;
        others.push((score, original_index, section));
    }

    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut track_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut result_sections = Vec::new();
    if let Some(speed_dial) = speed_dial_section
        && config.max_sections > 0
    {
        for item in &speed_dial.items {
            if let SuggestionHit::Track(track) = &item.row.hit {
                *track_counts.entry(track.video_id.clone()).or_default() += 1;
            }
        }
        result_sections.push(speed_dial);
    }

    for (_, _, mut section) in others {
        if result_sections.len() >= config.max_sections {
            break;
        }
        let protected = is_protected_section(&section.kind);
        section.items.retain(|item| match &item.row.hit {
            SuggestionHit::Track(track) => {
                let count = track_counts.entry(track.video_id.clone()).or_default();
                if protected {
                    *count += 1;
                    true
                } else if *count >= config.max_track_repeats {
                    false
                } else {
                    *count += 1;
                    true
                }
            }
            _ => true,
        });
        if !section.items.is_empty() {
            result_sections.push(section);
        }
    }

    HomeFeedPage {
        chips: official.chips.clone(),
        sections: result_sections,
        continuation: official.continuation.clone(),
        composition_mode: HomeCompositionMode::Personalized,
        stale: official.stale,
    }
}

/// Applies deterministic partial rotation inside a Speed Dial pool while preserving
/// every item and limiting same-artist clustering inside the first page of 9 cards.
fn rotate_speed_dial_items(items: &mut [super::HomeFeedItem], rng: &mut Xorshift64) {
    const PAGE_SIZE: usize = 9;
    const MAX_PER_ARTIST_FIRST_PAGE: usize = 2;

    if items.len() <= 1 {
        return;
    }

    if items.len() > PAGE_SIZE {
        // Rotate a bounded fraction of the pool into the front page so most cards remain
        // visible in adjacent cells while refreshing a few slots per pull-to-refresh.
        let tail_len = items.len() - PAGE_SIZE;
        let swaps = ((rng.next_u64() as usize) % 4 + 3)
            .min(tail_len)
            .min(PAGE_SIZE);
        for _ in 0..swaps {
            let front_idx = (rng.next_u64() as usize) % PAGE_SIZE;
            let back_idx = PAGE_SIZE + ((rng.next_u64() as usize) % tail_len);
            items.swap(front_idx, back_idx);
        }
    } else {
        let shift = 1 + ((rng.next_u64() as usize) % (items.len() - 1).min(3));
        items.rotate_left(shift);
    }

    // Rebalance the first page so a single artist does not dominate the visible 3x3 grid
    // whenever diverse candidates exist later in the pool.
    let page_len = items.len().min(PAGE_SIZE);
    let mut artist_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for i in 0..page_len {
        let artist_key = item_artist_key(&items[i]);
        if artist_key.is_empty() {
            continue;
        }
        let count = artist_counts.get(&artist_key).copied().unwrap_or(0);
        if count < MAX_PER_ARTIST_FIRST_PAGE {
            artist_counts.insert(artist_key, count + 1);
            continue;
        }
        if let Some(swap_idx) = ((page_len)..items.len()).find(|&j| {
            let candidate_artist = item_artist_key(&items[j]);
            candidate_artist.is_empty()
                || artist_counts.get(&candidate_artist).copied().unwrap_or(0)
                    < MAX_PER_ARTIST_FIRST_PAGE
        }) {
            items.swap(i, swap_idx);
            let new_artist = item_artist_key(&items[i]);
            if !new_artist.is_empty() {
                *artist_counts.entry(new_artist).or_default() += 1;
            }
        }
    }
}

fn item_artist_key(item: &super::HomeFeedItem) -> String {
    match &item.row.hit {
        SuggestionHit::Track(track) => track
            .artists
            .first()
            .map(|a| super::classifier::normalize_match_text(a))
            .unwrap_or_default(),
        SuggestionHit::Artist { title, .. } => super::classifier::normalize_match_text(title),
        _ => String::new(),
    }
}

fn is_protected_section(kind: &HomeSectionKind) -> bool {
    matches!(
        kind,
        HomeSectionKind::QuickPicks
            | HomeSectionKind::SpeedDial
            | HomeSectionKind::ForgottenFavorites
            | HomeSectionKind::MySupermix
            | HomeSectionKind::MyMix(_)
    )
}

fn section_priority(kind: &HomeSectionKind, time_bucket: Option<TimeOfDayBucket>) -> i64 {
    let base = match kind {
        HomeSectionKind::QuickPicks | HomeSectionKind::SpeedDial => 90,
        HomeSectionKind::ListenAgain | HomeSectionKind::ContinueListening => 85,
        HomeSectionKind::MySupermix | HomeSectionKind::ForgottenFavorites => 80,
        HomeSectionKind::YourFavorites => 78,
        HomeSectionKind::MyMix(_) | HomeSectionKind::DiscoverMix | HomeSectionKind::ReplayMix => 72,
        HomeSectionKind::NewReleaseMix | HomeSectionKind::NewReleases => 70,
        HomeSectionKind::RecommendedRadios | HomeSectionKind::SimilarToArtist => 65,
        HomeSectionKind::RecommendedAlbums | HomeSectionKind::RecommendedArtists => 60,
        HomeSectionKind::MoodActivityMix | HomeSectionKind::GenreMix => 58,
        HomeSectionKind::RecommendedPlaylists | HomeSectionKind::VersionsAndRemixes => 55,
        HomeSectionKind::RecommendedVideos | HomeSectionKind::RelatedArtistsMusic => 52,
        HomeSectionKind::CommunityPicks | HomeSectionKind::PopularSongs => 48,
        HomeSectionKind::RecommendedPodcasts => 45,
        HomeSectionKind::Generic => 40,
    };
    let time_bonus = match (time_bucket, kind) {
        (
            Some(TimeOfDayBucket::Morning),
            HomeSectionKind::QuickPicks | HomeSectionKind::NewReleaseMix,
        ) => 12,
        (
            Some(TimeOfDayBucket::Afternoon),
            HomeSectionKind::PopularSongs | HomeSectionKind::MySupermix,
        ) => 10,
        (
            Some(TimeOfDayBucket::Evening),
            HomeSectionKind::ListenAgain | HomeSectionKind::MyMix(_),
        ) => 10,
        (
            Some(TimeOfDayBucket::Night),
            HomeSectionKind::ForgottenFavorites | HomeSectionKind::MoodActivityMix,
        ) => 14,
        _ => 0,
    };
    base + time_bonus
}

struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}
