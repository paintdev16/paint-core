//! Dynamic, reusable Home Feed domain models, classification, local generators,
//! deterministic rotation, and account-scoped caching.

pub mod cache;
pub mod classifier;
pub mod generators;
pub mod rotation;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

use crate::{CatalogRow, HomeChip, HomePage, HomeSection, SuggestionHit, TrackThumbnail};

pub use cache::{HomeFeedCache, HomeFeedCacheConfig, HomeFeedCacheKey, HomeFeedRequestToken};
pub use classifier::{classify_section, normalize_match_text};
pub use generators::{
    ForgottenFavoritesConfig, LocalMixConfig, QuickPicksConfig, SpeedDialPoolConfig,
    SpeedDialPoolState, build_forgotten_favorites, build_local_mixes, build_quick_picks,
    build_speed_dial_pool, build_speed_dial_pool_with_state,
};
pub use rotation::{HomeRotationConfig, TimeOfDayBucket, compose_home_feed};

/// Indicates whether a Home Feed section came from YouTube Music or was generated locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HomeSectionProvenance {
    Official,
    LocalGenerated,
}

/// Visual layout hint for a Home Feed section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HomeSectionPresentation {
    HorizontalCarousel,
    VerticalList,
    Grid,
    FeaturedCard,
    MultiRowHorizontalList,
    Unknown,
}

/// Semantic category of a Home Feed section.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "index", rename_all = "snake_case")]
#[non_exhaustive]
pub enum HomeSectionKind {
    // History and preferences
    ForgottenFavorites,
    QuickPicks,
    SpeedDial,
    YourFavorites,
    ListenAgain,
    ContinueListening,
    SimilarToArtist,
    RecommendedAlbums,
    RecommendedArtists,
    // Personalized mixes
    MySupermix,
    MyMix(u8),
    DiscoverMix,
    NewReleaseMix,
    ReplayMix,
    GenreMix,
    MoodActivityMix,
    // Discovery
    RecommendedRadios,
    NewReleases,
    RecommendedPlaylists,
    VersionsAndRemixes,
    RecommendedVideos,
    RelatedArtistsMusic,
    CommunityPicks,
    PopularSongs,
    RecommendedPodcasts,
    // Fallback for unrecognized sections
    Generic,
}

impl HomeSectionKind {
    /// Stable snake_case identifier string suitable for API/JNI serialization.
    pub fn as_str(&self) -> String {
        match self {
            Self::ForgottenFavorites => "forgotten_favorites".to_owned(),
            Self::QuickPicks => "quick_picks".to_owned(),
            Self::SpeedDial => "speed_dial".to_owned(),
            Self::YourFavorites => "your_favorites".to_owned(),
            Self::ListenAgain => "listen_again".to_owned(),
            Self::ContinueListening => "continue_listening".to_owned(),
            Self::SimilarToArtist => "similar_to_artist".to_owned(),
            Self::RecommendedAlbums => "recommended_albums".to_owned(),
            Self::RecommendedArtists => "recommended_artists".to_owned(),
            Self::MySupermix => "my_supermix".to_owned(),
            Self::MyMix(n) => format!("my_mix_{n}"),
            Self::DiscoverMix => "discover_mix".to_owned(),
            Self::NewReleaseMix => "new_release_mix".to_owned(),
            Self::ReplayMix => "replay_mix".to_owned(),
            Self::GenreMix => "genre_mix".to_owned(),
            Self::MoodActivityMix => "mood_activity_mix".to_owned(),
            Self::RecommendedRadios => "recommended_radios".to_owned(),
            Self::NewReleases => "new_releases".to_owned(),
            Self::RecommendedPlaylists => "recommended_playlists".to_owned(),
            Self::VersionsAndRemixes => "versions_and_remixes".to_owned(),
            Self::RecommendedVideos => "recommended_videos".to_owned(),
            Self::RelatedArtistsMusic => "related_artists_music".to_owned(),
            Self::CommunityPicks => "community_picks".to_owned(),
            Self::PopularSongs => "popular_songs".to_owned(),
            Self::RecommendedPodcasts => "recommended_podcasts".to_owned(),
            Self::Generic => "generic".to_owned(),
        }
    }
}

/// Optional navigation target associated with a Home Feed section header or "More" button.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HomeSectionNavigation {
    pub browse_id: Option<String>,
    pub params: Option<String>,
    pub playlist_id: Option<String>,
    pub label: Option<String>,
}

impl HomeSectionNavigation {
    pub fn is_empty(&self) -> bool {
        self.browse_id.is_none()
            && self.params.is_none()
            && self.playlist_id.is_none()
            && self.label.is_none()
    }
}

/// A Home Feed activity/mood filter chip with stable identifier and raw service params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HomeFeedChip {
    pub id: String,
    pub title: String,
    pub params: Option<String>,
    pub browse_id: Option<String>,
    pub selected: bool,
}

impl From<&HomeChip> for HomeFeedChip {
    fn from(chip: &HomeChip) -> Self {
        let id = stable_chip_id(&chip.title, chip.params.as_deref());
        Self {
            id,
            title: chip.title.clone(),
            params: chip.params.clone(),
            browse_id: None,
            selected: chip.selected,
        }
    }
}

/// A single item inside a `HomeFeedSection`, preserving row metadata and radio availability.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HomeFeedItem {
    pub row: CatalogRow,
    pub radio_available: bool,
}

impl From<&CatalogRow> for HomeFeedItem {
    fn from(row: &CatalogRow) -> Self {
        let radio_available = matches!(
            row.hit,
            SuggestionHit::Track(_) | SuggestionHit::Album { .. } | SuggestionHit::Playlist(_)
        );
        Self {
            row: row.clone(),
            radio_available,
        }
    }
}

/// One rich Home Feed section with presentation, semantic kind, provenance, and navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HomeFeedSection {
    pub id: String,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub thumbnail: Option<TrackThumbnail>,
    pub own: bool,
    pub kind: HomeSectionKind,
    pub presentation: HomeSectionPresentation,
    pub items_per_column: Option<usize>,
    pub navigation: Option<HomeSectionNavigation>,
    pub provenance: HomeSectionProvenance,
    pub raw_renderer: Option<String>,
    pub items: Vec<HomeFeedItem>,
}

impl HomeFeedSection {
    /// Converts this rich section back into the legacy `HomeSection` representation.
    pub fn to_legacy_section(&self) -> HomeSection {
        HomeSection {
            title: self.title.clone(),
            strapline: self.subtitle.clone(),
            thumbnail: self.thumbnail.clone(),
            own: self.own,
            rows_per_column: self.items_per_column,
            rows: self.items.iter().map(|item| item.row.clone()).collect(),
        }
    }
}

/// Composition mode for the Home Feed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeCompositionMode {
    /// Preserves the exact order and sections returned by YouTube Music.
    #[default]
    Original,
    /// Combines official sections with eligible local sections and applies diversity/rotation.
    Personalized,
}

/// Full dynamic Home Feed page returned by the parser or composition engine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HomeFeedPage {
    pub chips: Vec<HomeFeedChip>,
    pub sections: Vec<HomeFeedSection>,
    pub continuation: Option<String>,
    pub composition_mode: HomeCompositionMode,
    pub stale: bool,
}

impl HomeFeedPage {
    /// Builds a `HomeFeedPage` from an existing legacy `HomePage`, preserving order and classifying sections.
    pub fn from_legacy(page: &HomePage) -> Self {
        let chips = page.chips.iter().map(HomeFeedChip::from).collect();
        let sections = page
            .sections
            .iter()
            .enumerate()
            .map(|(index, section)| {
                let presentation = if section.rows_per_column.is_some_and(|n| n > 1) {
                    HomeSectionPresentation::MultiRowHorizontalList
                } else {
                    HomeSectionPresentation::HorizontalCarousel
                };
                let items: Vec<HomeFeedItem> =
                    section.rows.iter().map(HomeFeedItem::from).collect();
                let kind = classifier::classify_section(
                    section.title.as_deref(),
                    section.strapline.as_deref(),
                    section.own,
                    None,
                    presentation,
                    section.rows_per_column,
                    &items,
                );
                let id = stable_section_id(
                    section.title.as_deref(),
                    None,
                    index,
                    HomeSectionProvenance::Official,
                );
                HomeFeedSection {
                    id,
                    title: section.title.clone(),
                    subtitle: section.strapline.clone(),
                    thumbnail: section.thumbnail.clone(),
                    own: section.own,
                    kind,
                    presentation,
                    items_per_column: section.rows_per_column,
                    navigation: None,
                    provenance: HomeSectionProvenance::Official,
                    raw_renderer: None,
                    items,
                }
            })
            .collect();
        Self {
            chips,
            sections,
            continuation: None,
            composition_mode: HomeCompositionMode::Original,
            stale: false,
        }
    }

    /// Converts this rich page back into the legacy `HomePage` type.
    pub fn to_legacy_page(&self) -> HomePage {
        HomePage {
            chips: self
                .chips
                .iter()
                .map(|chip| HomeChip {
                    title: chip.title.clone(),
                    params: chip.params.clone(),
                    selected: chip.selected,
                })
                .collect(),
            sections: self
                .sections
                .iter()
                .map(HomeFeedSection::to_legacy_section)
                .collect(),
        }
    }
}

pub(crate) fn stable_chip_id(title: &str, params: Option<&str>) -> String {
    if let Some(params) = params.filter(|value| !value.trim().is_empty()) {
        return format!("chip:{:016x}", fnv1a_64(params.as_bytes()));
    }
    let normalized = classifier::normalize_match_text(title);
    if !normalized.is_empty() {
        return format!("chip:{}", normalized.replace(' ', "_"));
    }
    format!("chip:{:016x}", fnv1a_64(title.as_bytes()))
}

pub(crate) fn stable_section_id(
    title: Option<&str>,
    navigation: Option<&HomeSectionNavigation>,
    index: usize,
    provenance: HomeSectionProvenance,
) -> String {
    let prefix = match provenance {
        HomeSectionProvenance::Official => "ytm",
        HomeSectionProvenance::LocalGenerated => "local",
    };
    if let Some(nav) = navigation {
        if let Some(browse_id) = nav.browse_id.as_deref().filter(|s| !s.is_empty()) {
            let key = nav
                .params
                .as_deref()
                .map(|p| format!("{browse_id}:{p}"))
                .unwrap_or_else(|| browse_id.to_owned());
            return format!("{prefix}:{:016x}", fnv1a_64(key.as_bytes()));
        }
        if let Some(playlist_id) = nav.playlist_id.as_deref().filter(|s| !s.is_empty()) {
            return format!("{prefix}:{:016x}", fnv1a_64(playlist_id.as_bytes()));
        }
    }
    if let Some(title) = title
        .map(classifier::normalize_match_text)
        .filter(|s| !s.is_empty())
    {
        return format!("{prefix}:{}_{index}", title.replace(' ', "_"));
    }
    format!("{prefix}:section_{index}")
}

pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
