use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::{ListeningEvent, SuggestionHit, Track, TrackThumbnail};

fn track(id: &str, title: &str, artist: &str) -> Track {
    Track {
        video_id: id.to_owned(),
        title: title.to_owned(),
        artists: vec![artist.to_owned()],
        album_title: None,
        duration_seconds: Some(200),
        thumbnails: vec![TrackThumbnail {
            url: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
            width: Some(480),
            height: Some(360),
        }],
        suggestion_details: None,
    }
}

fn event(id: &str, title: &str, artist: &str, played_at_unix: u64, seconds: u32) -> ListeningEvent {
    ListeningEvent {
        video_id: id.to_owned(),
        title: Some(title.to_owned()),
        artists: vec![artist.to_owned()],
        listened_seconds: seconds,
        played_at_unix,
    }
}

fn carousel_item(video_id: &str, title: &str, artist: &str) -> serde_json::Value {
    json!({
        "musicResponsiveListItemRenderer": {
            "overlay": {
                "musicItemThumbnailOverlayRenderer": {
                    "content": {
                        "musicPlayButtonRenderer": {
                            "playNavigationEndpoint": {
                                "watchEndpoint": { "videoId": video_id }
                            }
                        }
                    }
                }
            },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": title }] }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": artist }] }
                    }
                }
            ],
            "thumbnail": {
                "musicThumbnailRenderer": {
                    "thumbnail": {
                        "thumbnails": [{ "url": format!("https://img.example/{video_id}.jpg"), "width": 120, "height": 120 }]
                    }
                }
            }
        }
    })
}

fn rich_home_fixture() -> serde_json::Value {
    json!({
        "contents": {
            "singleColumnBrowseResultsRenderer": {
                "tabs": [{
                    "tabRenderer": {
                        "content": {
                            "sectionListRenderer": {
                                "header": {
                                    "chipCloudRenderer": {
                                        "chips": [
                                            {
                                                "chipCloudChipRenderer": {
                                                    "text": { "runs": [{ "text": "Relax" }] },
                                                    "isSelected": false,
                                                    "navigationEndpoint": {
                                                        "browseEndpoint": {
                                                            "browseId": "FEmusic_home",
                                                            "params": "ggMPOg1uX1JOQWZFeDByc2Jm"
                                                        }
                                                    }
                                                }
                                            },
                                            {
                                                "chipCloudChipRenderer": {
                                                    "text": { "runs": [{ "text": "Energize" }] },
                                                    "isSelected": true,
                                                    "onDeselectedCommand": {
                                                        "browseEndpoint": {
                                                            "browseId": "FEmusic_home",
                                                            "params": "clear_params"
                                                        }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                },
                                "contents": [
                                    {
                                        "musicCarouselShelfRenderer": {
                                            "numItemsPerColumn": "4",
                                            "header": {
                                                "musicCarouselShelfBasicHeaderRenderer": {
                                                    "title": { "runs": [{ "text": "Selecciones rápidas" }] },
                                                    "strapline": { "runs": [{ "text": "START RADIO FROM A SONG" }] },
                                                    "moreContentButton": {
                                                        "buttonRenderer": {
                                                            "text": { "runs": [{ "text": "Ver todo" }] },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "FEmusic_charts",
                                                                    "params": "more_params"
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            },
                                            "contents": [
                                                carousel_item("aaaaaaaaaaa", "Song One", "Artist A"),
                                                carousel_item("bbbbbbbbbbb", "Song Two", "Artist B")
                                            ]
                                        }
                                    },
                                    {
                                        "musicCarouselShelfRenderer": {
                                            "header": {
                                                "musicCarouselShelfBasicHeaderRenderer": {
                                                    "title": { "runs": [{ "text": "Listen again" }] }
                                                }
                                            },
                                            "contents": [
                                                carousel_item("ccccccccccc", "Song Three", "Artist C")
                                            ]
                                        }
                                    },
                                    {
                                        "someFutureCustomShelfRenderer": {
                                            "header": {
                                                "title": { "runs": [{ "text": "Experimental Shelf" }] }
                                            },
                                            "contents": [
                                                carousel_item("ddddddddddd", "Song Four", "Artist D")
                                            ]
                                        }
                                    }
                                ],
                                "continuations": [{
                                    "nextContinuationData": { "continuation": "next-home-token" }
                                }]
                            }
                        }
                    }
                }]
            }
        }
    })
}

#[test]
fn parses_rich_home_page_preserving_order_chips_metadata_and_unknown_sections() {
    let body = serde_json::to_vec(&rich_home_fixture()).unwrap();
    let (page, continuation) = crate::parser::parse_rich_home_page(&body).unwrap();

    assert_eq!(continuation.as_deref(), Some("next-home-token"));
    assert_eq!(page.continuation.as_deref(), Some("next-home-token"));
    assert_eq!(page.chips.len(), 2);
    assert_eq!(page.chips[0].title, "Relax");
    assert_eq!(
        page.chips[0].params.as_deref(),
        Some("ggMPOg1uX1JOQWZFeDByc2Jm")
    );
    assert_eq!(page.chips[0].browse_id.as_deref(), Some("FEmusic_home"));
    assert!(!page.chips[0].selected);
    assert!(page.chips[1].selected);
    assert_eq!(page.chips[1].params.as_deref(), Some("clear_params"));

    assert_eq!(page.sections.len(), 3);
    assert_eq!(page.sections[0].title.as_deref(), Some("Selecciones rápidas"));
    assert_eq!(
        page.sections[0].subtitle.as_deref(),
        Some("START RADIO FROM A SONG")
    );
    assert_eq!(
        page.sections[0].presentation,
        HomeSectionPresentation::MultiRowHorizontalList
    );
    assert_eq!(page.sections[0].items_per_column, Some(4));
    assert_eq!(page.sections[0].provenance, HomeSectionProvenance::Official);
    // Navigation browseId FEmusic_charts takes priority over title when structured metadata is present.
    assert_eq!(page.sections[0].kind, HomeSectionKind::PopularSongs);
    assert_eq!(
        page.sections[0]
            .navigation
            .as_ref()
            .and_then(|n| n.label.as_deref()),
        Some("Ver todo")
    );

    assert_eq!(page.sections[1].title.as_deref(), Some("Listen again"));
    assert_eq!(page.sections[1].kind, HomeSectionKind::ListenAgain);
    assert_eq!(
        page.sections[1].presentation,
        HomeSectionPresentation::HorizontalCarousel
    );

    // Unknown renderer is preserved generically with its rows intact.
    assert_eq!(
        page.sections[2].raw_renderer.as_deref(),
        Some("someFutureCustomShelfRenderer")
    );
    assert_eq!(
        page.sections[2].presentation,
        HomeSectionPresentation::Unknown
    );
    assert_eq!(page.sections[2].items.len(), 1);

    // Legacy conversion preserves chips, sections, and order.
    let legacy = page.to_legacy_page();
    assert_eq!(legacy.chips.len(), 2);
    assert_eq!(legacy.sections.len(), 3);
    assert_eq!(legacy.sections[0].rows.len(), 2);
}

#[test]
fn classifies_multilingual_section_titles_and_structured_playlist_ids() {
    assert_eq!(
        classify_section(
            Some("Favoritos olvidados"),
            None,
            false,
            None,
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &[],
        ),
        HomeSectionKind::ForgottenFavorites
    );
    assert_eq!(
        classify_section(
            Some("Forgotten Favorites"),
            None,
            false,
            None,
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &[],
        ),
        HomeSectionKind::ForgottenFavorites
    );
    assert_eq!(
        classify_section(
            Some("Mi Mix 3"),
            None,
            false,
            None,
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &[],
        ),
        HomeSectionKind::MyMix(3)
    );
    assert_eq!(
        classify_section(
            Some("My Supermix"),
            None,
            false,
            None,
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &[],
        ),
        HomeSectionKind::MySupermix
    );
    let nav = HomeSectionNavigation {
        playlist_id: Some("RDTMAK5uy_example".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        classify_section(
            Some("日本語タイトル"),
            None,
            false,
            Some(&nav),
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &[],
        ),
        HomeSectionKind::MySupermix
    );
}

#[test]
fn forgotten_favorites_respects_90_day_threshold_dates_dedup_and_diversity() {
    let day = 86_400u64;
    let now = 1_800_000_000u64;
    let old = now - 100 * day;
    let recent = now - 10 * day;

    // Empty history produces nothing.
    let config = ForgottenFavoritesConfig::default();
    assert!(build_forgotten_favorites(&[], &[], &HashSet::new(), None, now, &config).is_none());

    let events = vec![
        event("t1", "Alpha", "Artist A", old, 200),
        // Duplicate edition of t1 should be deduplicated.
        event("t1_dup", "Alpha (Official Audio)", "Artist A", old - day, 180),
        event("t2", "Beta", "Artist B", old - 5 * day, 220),
        event("t3", "Gamma", "Artist C", old - 20 * day, 190),
        event("t4", "Delta", "Artist D", old - 30 * day, 210),
        // Too recent (< 90 days) -> excluded.
        event("t_recent", "Recent Song", "Artist E", recent, 250),
        // Missing date (0) -> never fabricate dates -> excluded.
        event("t_nodate", "Undated Song", "Artist F", 0, 200),
        // Currently playing -> excluded.
        event("t_curr", "Current Song", "Artist G", old - 15 * day, 200),
        // Excess songs by Artist A -> capped by max_per_artist.
        event("t5", "Alpha 2", "Artist A", old - 12 * day, 200),
        event("t6", "Alpha 3", "Artist A", old - 14 * day, 200),
    ];
    let mut favs = HashSet::new();
    favs.insert("t2".to_owned());

    let section =
        build_forgotten_favorites(&events, &[], &favs, Some("t_curr"), now, &config).unwrap();
    assert_eq!(section.kind, HomeSectionKind::ForgottenFavorites);
    assert_eq!(section.provenance, HomeSectionProvenance::LocalGenerated);

    let ids: Vec<&str> = section
        .items
        .iter()
        .filter_map(|item| match &item.row.hit {
            SuggestionHit::Track(t) => Some(t.video_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(!ids.contains(&"t_recent"));
    assert!(!ids.contains(&"t_nodate"));
    assert!(!ids.contains(&"t_curr"));
    assert!(!ids.contains(&"t1_dup"));
    // Favorite track t2 should rank first.
    assert_eq!(ids[0], "t2");
    // At most 2 tracks by Artist A.
    let artist_a_count = section
        .items
        .iter()
        .filter(|item| matches!(&item.row.hit, SuggestionHit::Track(t) if t.artists.first().map(String::as_str) == Some("Artist A")))
        .count();
    assert!(artist_a_count <= config.max_per_artist);
}

#[test]
fn local_mixes_are_independent_coherent_and_avoid_current_cover() {
    let known = vec![
        track("a1", "One", "Band X"),
        track("a2", "Two", "Band X"),
        track("a3", "Three", "Band X"),
        track("b1", "Four", "Band Y"),
    ];
    let related = vec![track("a4", "Four X", "Band X")];
    let mixes = build_local_mixes(&known, &related, Some("a1"), &LocalMixConfig::default());
    assert_eq!(mixes.len(), 1);
    let mix = &mixes[0];
    assert_eq!(mix.provenance, HomeSectionProvenance::LocalGenerated);
    assert_eq!(mix.items.len(), 4);
    assert_eq!(mix.title.as_deref(), Some("Band X Mix"));
    // Should prefer cover image from a track other than the current track a1.
    assert_eq!(
        mix.thumbnail.as_ref().map(|t| t.url.as_str()),
        Some("https://i.ytimg.com/vi/a2/hqdefault.jpg")
    );
}

#[test]
fn rotation_is_deterministic_preserves_original_and_varies_across_seeds() {
    let body = serde_json::to_vec(&rich_home_fixture()).unwrap();
    let (official, _) = crate::parser::parse_rich_home_page(&body).unwrap();
    let local = vec![
        build_quick_picks(
            &[
                track("q1", "Q1", "Artist 1"),
                track("q2", "Q2", "Artist 2"),
                track("q3", "Q3", "Artist 3"),
                track("q4", "Q4", "Artist 4"),
            ],
            &[],
            &[],
            &HashSet::new(),
            None,
            &QuickPicksConfig::default(),
        )
        .unwrap(),
    ];

    // Original mode preserves exact order untouched.
    let original_out = compose_home_feed(
        &official,
        local.clone(),
        &HashSet::new(),
        &HomeRotationConfig {
            mode: HomeCompositionMode::Original,
            seed: 42,
            ..Default::default()
        },
    );
    assert_eq!(original_out.sections.len(), official.sections.len());
    assert_eq!(original_out.sections[0].id, official.sections[0].id);
    assert_eq!(original_out.composition_mode, HomeCompositionMode::Original);

    // Personalized mode with identical seed is deterministic.
    let cfg = HomeRotationConfig {
        mode: HomeCompositionMode::Personalized,
        seed: 7,
        hour_of_day: Some(22),
        ..Default::default()
    };
    let run1 = compose_home_feed(&official, local.clone(), &HashSet::new(), &cfg);
    let run2 = compose_home_feed(&official, local.clone(), &HashSet::new(), &cfg);
    let ids1: Vec<_> = run1.sections.iter().map(|s| s.id.as_str()).collect();
    let ids2: Vec<_> = run2.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids1, ids2);
    assert_eq!(run1.composition_mode, HomeCompositionMode::Personalized);
    assert!(ids1.contains(&"local:quick_picks"));

    // Marking previously shown sections penalizes them on refresh.
    let mut shown = HashSet::new();
    shown.insert(ids1[0].to_owned());
    let run_next = compose_home_feed(
        &official,
        local,
        &shown,
        &HomeRotationConfig { seed: 99, ..cfg },
    );
    assert_ne!(
        run_next.sections.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ids1
    );
}

#[test]
fn cache_isolates_accounts_and_filters_rejects_stale_responses_and_retains_on_error() {
    let cache = HomeFeedCache::new(HomeFeedCacheConfig {
        ttl: Duration::from_secs(60),
        max_entries: 8,
        max_recently_shown_sections: 10,
        max_recently_shown_tracks: 10,
    });
    let t0 = Instant::now();
    let acct1_all = HomeFeedCacheKey::new("acct-1", None);
    let acct1_relax = HomeFeedCacheKey::new("acct-1", Some("relax"));
    let acct2_all = HomeFeedCacheKey::new("acct-2", None);

    let (page, _) =
        crate::parser::parse_rich_home_page(&serde_json::to_vec(&rich_home_fixture()).unwrap())
            .unwrap();

    // Out-of-order response protection.
    let old_tok = cache.begin_request(&acct1_all);
    let new_tok = cache.begin_request(&acct1_all);
    assert!(cache.finish_request(&new_tok, page.clone(), t0));
    assert!(!cache.finish_request(&old_tok, HomeFeedPage::default(), t0));

    let tok_relax = cache.begin_request(&acct1_relax);
    assert!(cache.finish_request(&tok_relax, page.clone(), t0));
    let tok_acct2 = cache.begin_request(&acct2_all);
    assert!(cache.finish_request(&tok_acct2, page.clone(), t0));

    // Fresh before TTL, missing after TTL, stale preserved for network errors.
    assert!(cache.get(&acct1_all, t0 + Duration::from_secs(30)).is_some());
    assert!(cache.get(&acct1_all, t0 + Duration::from_secs(61)).is_none());
    assert!(cache.get_stale(&acct1_all).unwrap().stale);

    // Invalidating acct-1 leaves acct-2 intact.
    cache.invalidate_account("acct-1");
    assert!(cache.get_stale(&acct1_all).is_none());
    assert!(cache.get_stale(&acct1_relax).is_none());
    assert!(cache.get(&acct2_all, t0).is_some());
}
