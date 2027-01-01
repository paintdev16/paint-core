//! Structured-first classification for Home Feed sections.

use super::{HomeFeedItem, HomeSectionKind, HomeSectionNavigation, HomeSectionPresentation};
use crate::SuggestionHit;

/// Classifies a Home Feed section prioritizing structured metadata (IDs, presentation,
/// item kinds) before falling back to multilingual title cues.
pub fn classify_section(
    title: Option<&str>,
    subtitle: Option<&str>,
    _own: bool,
    navigation: Option<&HomeSectionNavigation>,
    presentation: HomeSectionPresentation,
    items_per_column: Option<usize>,
    items: &[HomeFeedItem],
) -> HomeSectionKind {
    // 1. Structured navigation identifiers (language-independent).
    if let Some(nav) = navigation {
        if let Some(browse_id) = nav.browse_id.as_deref() {
            match browse_id {
                "FEmusic_new_releases" | "FEmusic_new_releases_albums" => {
                    return HomeSectionKind::NewReleases;
                }
                "FEmusic_charts" => return HomeSectionKind::PopularSongs,
                "FEmusic_liked_playlists" | "FEmusic_liked_videos" => {
                    return HomeSectionKind::YourFavorites;
                }
                "FEmusic_history" | "FEmusic_listen_again" => {
                    return HomeSectionKind::ListenAgain;
                }
                "FEmusic_podcasts" | "FEmusic_library_non_music_audio_list" => {
                    return HomeSectionKind::RecommendedPodcasts;
                }
                "FEmusic_moods_and_genres" => return HomeSectionKind::MoodActivityMix,
                _ => {}
            }
        }
        if let Some(playlist_id) = nav.playlist_id.as_deref() {
            if let Some(kind) = classify_playlist_id(playlist_id) {
                return kind;
            }
        }
    }

    // 2. Multilingual title/subtitle cues (EN, ES, PT, FR, DE).
    let norm_title = title.map(normalize_match_text).unwrap_or_default();
    let norm_subtitle = subtitle.map(normalize_match_text).unwrap_or_default();

    if !norm_title.is_empty() {
        if let Some(kind) = classify_by_title(&norm_title, &norm_subtitle) {
            return kind;
        }
    }

    // 3. Structured item-content heuristics (language-independent).
    if !items.is_empty() {
        let total = items.len();
        let mut tracks = 0usize;
        let mut videos = 0usize;
        let mut albums = 0usize;
        let mut artists = 0usize;
        let mut playlists = 0usize;
        let mut podcasts = 0usize;
        let mut supermix = false;
        let mut mix_number: Option<u8> = None;

        for item in items {
            match &item.row.hit {
                SuggestionHit::Track(track) => {
                    tracks += 1;
                    if track
                        .suggestion_details
                        .as_ref()
                        .and_then(|d| d.kind)
                        == Some(crate::SuggestedTrackKind::Video)
                    {
                        videos += 1;
                    }
                }
                SuggestionHit::Album { .. } => albums += 1,
                SuggestionHit::Artist { .. } => artists += 1,
                SuggestionHit::Playlist(pl) => {
                    playlists += 1;
                    match classify_playlist_id(&pl.playlist_id) {
                        Some(HomeSectionKind::MySupermix) => supermix = true,
                        Some(HomeSectionKind::MyMix(n)) if mix_number.is_none() => {
                            mix_number = Some(n);
                        }
                        _ => {}
                    }
                }
                SuggestionHit::PodcastShow(_) | SuggestionHit::PodcastEpisode(_) => {
                    podcasts += 1;
                }
            }
        }

        if supermix && playlists * 2 >= total {
            return HomeSectionKind::MySupermix;
        }
        if let Some(n) = mix_number
            && playlists == total
            && total == 1
        {
            return HomeSectionKind::MyMix(n);
        }
        if podcasts * 2 >= total {
            return HomeSectionKind::RecommendedPodcasts;
        }
        if videos > 0 && videos * 2 >= total {
            return HomeSectionKind::RecommendedVideos;
        }
        let distinct_categories = usize::from(tracks > 0)
            + usize::from(albums > 0)
            + usize::from(artists > 0)
            + usize::from(playlists > 0);
        if presentation == HomeSectionPresentation::MultiRowHorizontalList
            && distinct_categories >= 2
            && (items_per_column.unwrap_or(0) >= 2 || total >= 3)
        {
            return HomeSectionKind::SpeedDial;
        }
        if (presentation == HomeSectionPresentation::Grid
            || (presentation == HomeSectionPresentation::MultiRowHorizontalList
                && items_per_column == Some(3)))
            && title.is_none()
            && total >= 6
        {
            return HomeSectionKind::SpeedDial;
        }
        if artists * 2 > total {
            return HomeSectionKind::RecommendedArtists;
        }
        if albums * 2 > total {
            return HomeSectionKind::RecommendedAlbums;
        }
        if presentation == HomeSectionPresentation::MultiRowHorizontalList
            && items_per_column.unwrap_or(0) >= 3
            && tracks * 2 > total
        {
            return HomeSectionKind::QuickPicks;
        }
    }

    HomeSectionKind::Generic
}

fn classify_playlist_id(playlist_id: &str) -> Option<HomeSectionKind> {
    if playlist_id == "LM" {
        return Some(HomeSectionKind::YourFavorites);
    }
    if playlist_id.starts_with("RDTMAK5uy_") {
        return Some(HomeSectionKind::MySupermix);
    }
    if playlist_id.starts_with("RDCLAK5uy_") {
        return Some(HomeSectionKind::RecommendedPlaylists);
    }
    if playlist_id.starts_with("RDAMVM") || playlist_id.starts_with("RDAMPL") {
        return Some(HomeSectionKind::RecommendedRadios);
    }
    None
}

fn classify_by_title(title: &str, subtitle: &str) -> Option<HomeSectionKind> {
    // History & preferences
    if contains_any(
        title,
        &[
            "forgotten favorites",
            "favoritos olvidados",
            "favoritas esquecidas",
            "favoris oublies",
            "vergessene favoriten",
        ],
    ) {
        return Some(HomeSectionKind::ForgottenFavorites);
    }
    if contains_any(
        title,
        &[
            "quick picks",
            "selecciones rapidas",
            "escolhas rapidas",
            "selection rapide",
            "schnellauswahl",
        ],
    ) {
        return Some(HomeSectionKind::QuickPicks);
    }
    if contains_any(
        title,
        &[
            "speed dial",
            "acceso rapido",
            "discagem rapida",
            "acces rapide",
            "kurzwahl",
        ],
    ) {
        return Some(HomeSectionKind::SpeedDial);
    }
    if contains_any(
        title,
        &[
            "your favorites",
            "tus favoritos",
            "your likes",
            "tus me gusta",
            "seus favoritos",
            "vos favoris",
        ],
    ) {
        return Some(HomeSectionKind::YourFavorites);
    }
    if contains_any(
        title,
        &[
            "listen again",
            "volver a escuchar",
            "vuelve a escuchar",
            "ouvir novamente",
            "recouter",
            "noch einmal anhoren",
        ],
    ) {
        return Some(HomeSectionKind::ListenAgain);
    }
    if contains_any(
        title,
        &[
            "continue listening",
            "continuar escuchando",
            "sigue escuchando",
            "continuar ouvindo",
        ],
    ) {
        return Some(HomeSectionKind::ContinueListening);
    }
    if contains_any(
        title,
        &[
            "similar to",
            "similar a",
            "parecido a",
            "similaire a",
            "ahnlich wie",
        ],
    ) || contains_any(subtitle, &["similar to", "similar a"])
    {
        return Some(HomeSectionKind::SimilarToArtist);
    }

    // Personalized mixes
    if contains_any(title, &["my supermix", "mi supermix", "supermix"]) {
        return Some(HomeSectionKind::MySupermix);
    }
    for n in 1..=7u8 {
        if title == format!("my mix {n}")
            || title == format!("mi mix {n}")
            || title == format!("meu mix {n}")
            || title == format!("mon mix {n}")
            || title == format!("mein mix {n}")
        {
            return Some(HomeSectionKind::MyMix(n));
        }
    }
    if contains_any(
        title,
        &[
            "discover mix",
            "mix descubrimiento",
            "mix para descubrir",
            "descobertas",
        ],
    ) {
        return Some(HomeSectionKind::DiscoverMix);
    }
    if contains_any(
        title,
        &["new release mix", "mix de novedades", "mix lancamentos"],
    ) {
        return Some(HomeSectionKind::NewReleaseMix);
    }
    if contains_any(
        title,
        &["replay mix", "mix de repeticion", "mix para repetir"],
    ) {
        return Some(HomeSectionKind::ReplayMix);
    }
    if contains_any(
        title,
        &[
            "mixed for you",
            "mixes para ti",
            "mixes personalizados",
            "mixes para voce",
        ],
    ) {
        return Some(HomeSectionKind::MoodActivityMix);
    }
    if contains_any(title, &["mixes by genre", "mixes por genero"]) {
        return Some(HomeSectionKind::GenreMix);
    }

    // Discovery
    if contains_any(
        title,
        &[
            "recommended radios",
            "radios recomendadas",
            "estaciones recomendadas",
            "radios para ti",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedRadios);
    }
    if contains_any(
        title,
        &[
            "new releases",
            "nuevos lanzamientos",
            "novos lancamentos",
            "nouveautes",
            "neuerscheinungen",
            "new albums and singles",
            "nuevos albumes y sencillos",
        ],
    ) {
        return Some(HomeSectionKind::NewReleases);
    }
    if contains_any(
        title,
        &[
            "recommended albums",
            "albumes recomendados",
            "albuns recomendados",
            "recommended releases",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedAlbums);
    }
    if contains_any(
        title,
        &[
            "recommended artists",
            "artistas recomendados",
            "artists you might like",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedArtists);
    }
    if contains_any(
        title,
        &[
            "recommended playlists",
            "playlists recomendadas",
            "listas recomendadas",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedPlaylists);
    }
    if contains_any(
        title,
        &["covers and remixes", "versiones y remixes", "remixes"],
    ) {
        return Some(HomeSectionKind::VersionsAndRemixes);
    }
    if contains_any(
        title,
        &[
            "recommended music videos",
            "videoclips recomendados",
            "videos musicales recomendados",
            "music videos for you",
            "videos para ti",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedVideos);
    }
    if contains_any(
        title,
        &[
            "from your library",
            "musica de artistas relacionados",
            "because you listened",
            "porque escuchaste",
        ],
    ) {
        return Some(HomeSectionKind::RelatedArtistsMusic);
    }
    if contains_any(
        title,
        &[
            "from the community",
            "selecciones de la comunidad",
            "de la comunidad",
            "da comunidade",
            "de la communaute",
            "aus der community",
        ],
    ) {
        return Some(HomeSectionKind::CommunityPicks);
    }
    if contains_any(
        title,
        &[
            "trending",
            "canciones populares",
            "tendencias",
            "popular songs",
            "top songs",
            "em alta",
        ],
    ) {
        return Some(HomeSectionKind::PopularSongs);
    }
    if contains_any(
        title,
        &[
            "recommended podcasts",
            "podcasts recomendados",
            "podcasts for you",
            "podcasts para ti",
        ],
    ) {
        return Some(HomeSectionKind::RecommendedPodcasts);
    }

    None
}

fn contains_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| text.contains(pattern))
}

/// Lowercases and folds common diacritics for language-tolerant matching.
pub fn normalize_match_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        let mapped = match lower {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'Á' | 'À' | 'Ä' | 'Â' | 'Ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' | 'É' | 'È' | 'Ë' | 'Ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' | 'Í' | 'Ì' | 'Ï' | 'Î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' | 'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' | 'Ú' | 'Ù' | 'Ü' | 'Û' => 'u',
            'ñ' | 'Ñ' => 'n',
            'ç' | 'Ç' => 'c',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        };
        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}
