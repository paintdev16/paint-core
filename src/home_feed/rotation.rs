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
        return page;
    }

    let mut pool = official.sections.clone();
    let existing_ids: HashSet<String> = pool.iter().map(|s| s.id.clone()).collect();
    for local in local_sections {
        if !existing_ids.contains(&local.id) && !local.items.is_empty() {
            pool.push(local);
        }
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

    let mut scored: Vec<(i64, usize, HomeFeedSection)> = pool
        .into_iter()
        .enumerate()
        .map(|(original_index, mut section)| {
            let base = section_priority(&section.kind, time_bucket);
            let rotation_jitter = (rng.next_u64() % 25) as i64;
            let novelty_bonus = if previously_shown_section_ids.contains(&section.id) {
                -12
            } else {
                10
            };
            // Gently rotate items inside non-empty multi-item sections only on explicit refresh.
            if section.items.len() > 3 {
                let shift = (rng.next_u64() as usize) % section.items.len().min(3);
                if shift > 0 {
                    section.items.rotate_left(shift);
                }
            }
            let score = base + novelty_bonus + rotation_jitter;
            (score, original_index, section)
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut track_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut result_sections = Vec::new();
    for (_, _, mut section) in scored {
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
        (Some(TimeOfDayBucket::Morning), HomeSectionKind::QuickPicks | HomeSectionKind::NewReleaseMix) => 12,
        (Some(TimeOfDayBucket::Afternoon), HomeSectionKind::PopularSongs | HomeSectionKind::MySupermix) => 10,
        (Some(TimeOfDayBucket::Evening), HomeSectionKind::ListenAgain | HomeSectionKind::MyMix(_)) => 10,
        (Some(TimeOfDayBucket::Night), HomeSectionKind::ForgottenFavorites | HomeSectionKind::MoodActivityMix) => 14,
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
