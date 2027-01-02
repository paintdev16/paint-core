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
    assert_eq!(
        page.sections[0].title.as_deref(),
        Some("Selecciones rápidas")
    );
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
        event(
            "t1_dup",
            "Alpha (Official Audio)",
            "Artist A",
            old - day,
            180,
        ),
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
        run_next
            .sections
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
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
    assert!(
        cache
            .get(&acct1_all, t0 + Duration::from_secs(30))
            .is_some()
    );
    assert!(
        cache
            .get(&acct1_all, t0 + Duration::from_secs(61))
            .is_none()
    );
    assert!(cache.get_stale(&acct1_all).unwrap().stale);

    // Invalidating acct-1 leaves acct-2 intact.
    cache.invalidate_account("acct-1");
    assert!(cache.get_stale(&acct1_all).is_none());
    assert!(cache.get_stale(&acct1_relax).is_none());
    assert!(cache.get(&acct2_all, t0).is_some());
}

#[test]
fn own_track_section_without_history_signal_is_not_listen_again() {
    let items = vec![
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Track(track("t1", "Song 1", "Artist 1")),
            subtitle: None,
            credits_browse_id: None,
        }),
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Track(track("t2", "Song 2", "Artist 2")),
            subtitle: None,
            credits_browse_id: None,
        }),
    ];
    let kind = classify_section(
        Some("Para ti"),
        None,
        true,
        None,
        HomeSectionPresentation::HorizontalCarousel,
        None,
        &items,
    );
    assert_ne!(kind, HomeSectionKind::ListenAgain);
    assert_eq!(kind, HomeSectionKind::Generic);

    // Explicit history browse_id still classifies as ListenAgain.
    let history_nav = HomeSectionNavigation {
        browse_id: Some("FEmusic_history".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        classify_section(
            Some("Cualquier título"),
            None,
            true,
            Some(&history_nav),
            HomeSectionPresentation::HorizontalCarousel,
            None,
            &items,
        ),
        HomeSectionKind::ListenAgain
    );
}

#[test]
fn classifies_mixed_multirow_section_as_speed_dial() {
    let items = vec![
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Track(track("t1", "Song 1", "Artist 1")),
            subtitle: None,
            credits_browse_id: None,
        }),
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Album {
                browse_id: "MPREb_album1".to_owned(),
                title: "Album 1".to_owned(),
                thumbnails: Vec::new(),
            },
            subtitle: None,
            credits_browse_id: None,
        }),
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Artist {
                browse_id: "UCartist1".to_owned(),
                title: "Artist 1".to_owned(),
                thumbnails: Vec::new(),
            },
            subtitle: None,
            credits_browse_id: None,
        }),
        HomeFeedItem::from(&crate::CatalogRow {
            hit: SuggestionHit::Playlist(crate::PlaylistResult {
                playlist_id: "RDCLAK5uy_example".to_owned(),
                title: "Playlist 1".to_owned(),
                author: None,
                thumbnails: Vec::new(),
            }),
            subtitle: None,
            credits_browse_id: None,
        }),
    ];
    let kind = classify_section(
        None,
        None,
        true,
        None,
        HomeSectionPresentation::MultiRowHorizontalList,
        Some(3),
        &items,
    );
    assert_eq!(kind, HomeSectionKind::SpeedDial);
}

#[test]
fn personalized_seed_zero_preserves_order_and_items_without_rotate_left() {
    let qp_items: Vec<HomeFeedItem> = ["t1", "t2", "t3", "t4", "t5"]
        .into_iter()
        .map(|id| {
            HomeFeedItem::from(&crate::CatalogRow {
                hit: SuggestionHit::Track(track(id, id, "Artist")),
                subtitle: None,
                credits_browse_id: None,
            })
        })
        .collect();
    let official = HomeFeedPage {
        chips: Vec::new(),
        sections: vec![
            HomeFeedSection {
                id: "ytm:albums".to_owned(),
                title: Some("Albums".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: false,
                kind: HomeSectionKind::RecommendedAlbums,
                presentation: HomeSectionPresentation::HorizontalCarousel,
                items_per_column: None,
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: qp_items.clone(),
            },
            HomeFeedSection {
                id: "ytm:quick_picks".to_owned(),
                title: Some("Quick Picks".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::QuickPicks,
                presentation: HomeSectionPresentation::MultiRowHorizontalList,
                items_per_column: Some(4),
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: qp_items.clone(),
            },
            HomeFeedSection {
                id: "ytm:mix1".to_owned(),
                title: Some("My Mix 1".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::MyMix(1),
                presentation: HomeSectionPresentation::HorizontalCarousel,
                items_per_column: None,
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: qp_items.clone(),
            },
            HomeFeedSection {
                id: "ytm:forgotten".to_owned(),
                title: Some("Forgotten Favorites".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::ForgottenFavorites,
                presentation: HomeSectionPresentation::MultiRowHorizontalList,
                items_per_column: Some(4),
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: qp_items.clone(),
            },
        ],
        continuation: Some("tok-1".to_owned()),
        composition_mode: HomeCompositionMode::Original,
        stale: false,
    };

    let item_ids = |section: &HomeFeedSection| -> Vec<String> {
        section
            .items
            .iter()
            .filter_map(|item| match &item.row.hit {
                SuggestionHit::Track(t) => Some(t.video_id.clone()),
                _ => None,
            })
            .collect()
    };

    // Original keeps exact order and every item.
    let original = compose_home_feed(
        &official,
        Vec::new(),
        &HashSet::new(),
        &HomeRotationConfig {
            mode: HomeCompositionMode::Original,
            seed: 42,
            ..Default::default()
        },
    );
    assert_eq!(
        original
            .sections
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["ytm:albums", "ytm:quick_picks", "ytm:mix1", "ytm:forgotten"]
    );
    for section in &original.sections {
        assert_eq!(item_ids(section), ["t1", "t2", "t3", "t4", "t5"]);
    }

    // Personalized with seed == 0 preserves official order, item order, and full contents.
    let initial_personalized = compose_home_feed(
        &official,
        Vec::new(),
        &HashSet::new(),
        &HomeRotationConfig {
            mode: HomeCompositionMode::Personalized,
            seed: 0,
            max_track_repeats: 1,
            ..Default::default()
        },
    );
    assert_eq!(
        initial_personalized.composition_mode,
        HomeCompositionMode::Personalized
    );
    assert_eq!(
        initial_personalized
            .sections
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["ytm:albums", "ytm:quick_picks", "ytm:mix1", "ytm:forgotten"]
    );
    for section in &initial_personalized.sections {
        assert_eq!(item_ids(section), ["t1", "t2", "t3", "t4", "t5"]);
    }

    // Personalized with seed > 0 applies rotation while protecting key sections from trimming.
    let refreshed = compose_home_feed(
        &official,
        Vec::new(),
        &HashSet::new(),
        &HomeRotationConfig {
            mode: HomeCompositionMode::Personalized,
            seed: 12345,
            max_track_repeats: 1,
            ..Default::default()
        },
    );
    let qp = refreshed
        .sections
        .iter()
        .find(|s| s.id == "ytm:quick_picks")
        .unwrap();
    let mix = refreshed
        .sections
        .iter()
        .find(|s| s.id == "ytm:mix1")
        .unwrap();
    let ff = refreshed
        .sections
        .iter()
        .find(|s| s.id == "ytm:forgotten")
        .unwrap();
    assert_eq!(qp.items.len(), 5);
    assert_eq!(mix.items.len(), 5);
    assert_eq!(ff.items.len(), 5);
    assert_ne!(
        refreshed
            .sections
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["ytm:albums", "ytm:quick_picks", "ytm:mix1", "ytm:forgotten"]
    );
}

#[test]
fn parses_official_speed_dial_with_27_items_keeping_same_title_distinct_ids() {
    let mut items = Vec::new();
    for i in 0..27 {
        // First two items intentionally share the exact same title with different IDs (versions/remixes).
        let title = if i < 2 {
            "Same Title".to_owned()
        } else {
            format!("Track {i}")
        };
        items.push(carousel_item(
            &format!("id_{i:08}"),
            &title,
            &format!("Artist {}", i % 10),
        ));
    }
    let payload = json!({
        "contents": {
            "sectionListRenderer": {
                "contents": [{
                    "musicCarouselShelfRenderer": {
                        "numItemsPerColumn": "3",
                        "header": {
                            "musicCarouselShelfBasicHeaderRenderer": {
                                "title": { "runs": [{ "text": "Acceso rápido" }] }
                            }
                        },
                        "contents": items
                    }
                }]
            }
        }
    });
    let (page, _) =
        crate::parser::parse_rich_home_page(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert_eq!(page.sections.len(), 1);
    let sd = &page.sections[0];
    assert_eq!(sd.kind, HomeSectionKind::SpeedDial);
    assert_eq!(sd.items.len(), 27);
    let ids: HashSet<&str> = sd
        .items
        .iter()
        .map(|item| item.row.hit.dedup_key().1)
        .collect();
    assert_eq!(ids.len(), 27);
    assert!(ids.contains("id_00000000"));
    assert!(ids.contains("id_00000001"));
}

#[test]
fn personalized_anchors_speed_dial_at_index_zero_and_rotates_partially_on_refresh() {
    let sd_items: Vec<HomeFeedItem> = (0..27)
        .map(|i| {
            HomeFeedItem::from(&crate::CatalogRow {
                hit: SuggestionHit::Track(track(
                    &format!("sd_{i:02}"),
                    &format!("Song {i}"),
                    &format!("Artist {}", i % 6),
                )),
                subtitle: None,
                credits_browse_id: None,
            })
        })
        .collect();
    let other_items: Vec<HomeFeedItem> = (0..5)
        .map(|i| {
            HomeFeedItem::from(&crate::CatalogRow {
                hit: SuggestionHit::Track(track(&format!("other_{i}"), &format!("O{i}"), "OA")),
                subtitle: None,
                credits_browse_id: None,
            })
        })
        .collect();
    let official = HomeFeedPage {
        chips: Vec::new(),
        sections: vec![
            HomeFeedSection {
                id: "ytm:quick_picks".to_owned(),
                title: Some("Quick Picks".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::QuickPicks,
                presentation: HomeSectionPresentation::MultiRowHorizontalList,
                items_per_column: Some(4),
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: other_items.clone(),
            },
            HomeFeedSection {
                id: "ytm:speed_dial".to_owned(),
                title: Some("Speed dial".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::SpeedDial,
                presentation: HomeSectionPresentation::MultiRowHorizontalList,
                items_per_column: Some(3),
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: sd_items.clone(),
            },
            HomeFeedSection {
                id: "ytm:supermix".to_owned(),
                title: Some("My Supermix".to_owned()),
                subtitle: None,
                thumbnail: None,
                own: true,
                kind: HomeSectionKind::MySupermix,
                presentation: HomeSectionPresentation::HorizontalCarousel,
                items_per_column: None,
                navigation: None,
                provenance: HomeSectionProvenance::Official,
                raw_renderer: None,
                items: other_items,
            },
        ],
        continuation: None,
        composition_mode: HomeCompositionMode::Original,
        stale: false,
    };

    // seed == 0 keeps exact official order (Quick Picks first, SpeedDial untouched).
    let initial = compose_home_feed(
        &official,
        Vec::new(),
        &HashSet::new(),
        &HomeRotationConfig {
            mode: HomeCompositionMode::Personalized,
            seed: 0,
            ..Default::default()
        },
    );
    assert_eq!(initial.sections[0].id, "ytm:quick_picks");
    assert_eq!(initial.sections[1].id, "ytm:speed_dial");
    assert_eq!(initial.sections[1].items.len(), 27);
    assert_eq!(initial.sections[1].items[0].row.hit.dedup_key().1, "sd_00");

    // seed > 0 anchors SpeedDial at index 0, preserves all 27 items, rotates partially,
    // and keeps artist clustering bounded on the first page of 9.
    for seed in [1u64, 7, 42, 99] {
        let out = compose_home_feed(
            &official,
            Vec::new(),
            &HashSet::new(),
            &HomeRotationConfig {
                mode: HomeCompositionMode::Personalized,
                seed,
                ..Default::default()
            },
        );
        assert_eq!(out.sections[0].kind, HomeSectionKind::SpeedDial);
        assert_eq!(out.sections[0].items.len(), 27);
        let original_front: HashSet<&str> = sd_items[..9]
            .iter()
            .map(|i| i.row.hit.dedup_key().1)
            .collect();
        let new_front: HashSet<&str> = out.sections[0].items[..9]
            .iter()
            .map(|i| i.row.hit.dedup_key().1)
            .collect();
        let kept = original_front.intersection(&new_front).count();
        assert!(kept >= 3 && kept <= 9, "seed={seed} kept={kept}");
        // All 27 distinct IDs remain intact.
        let all_ids: HashSet<&str> = out.sections[0]
            .items
            .iter()
            .map(|i| i.row.hit.dedup_key().1)
            .collect();
        assert_eq!(all_ids.len(), 27);
        // No artist exceeds 2 entries on the first page of 9.
        let mut counts = std::collections::HashMap::<String, usize>::new();
        for item in &out.sections[0].items[..9] {
            if let SuggestionHit::Track(t) = &item.row.hit {
                *counts.entry(t.artists[0].clone()).or_default() += 1;
            }
        }
        assert!(counts.values().all(|&c| c <= 2), "counts={counts:?}");
    }
}

#[test]
fn build_speed_dial_pool_respects_empty_history_semi_persistence_and_artist_diversity() {
    let config = SpeedDialPoolConfig::default();

    // Without real user history, never invent data or emit public collections.
    let collections: Vec<crate::CatalogRow> = (0..6)
        .map(|i| crate::CatalogRow {
            hit: SuggestionHit::Playlist(crate::PlaylistResult {
                playlist_id: if i == 0 {
                    "LM".to_owned()
                } else {
                    format!("RDTMAK5uy_mix{i}")
                },
                title: format!("Mix {i}"),
                author: None,
                thumbnails: Vec::new(),
            }),
            subtitle: None,
            credits_browse_id: None,
        })
        .collect();
    assert!(build_speed_dial_pool(&[], &[], &collections, &[], &[], 1, &config).is_none());

    let history_tracks: Vec<Track> = (0..22)
        .map(|i| {
            let title = if i < 2 {
                "Duplicate Title".to_owned()
            } else {
                format!("Hist {i}")
            };
            track(&format!("h_{i:02}"), &title, &format!("Art {}", i % 11))
        })
        .collect();
    let related_tracks: Vec<Track> = (0..12)
        .map(|i| {
            track(
                &format!("r_{i:02}"),
                &format!("Rel {i}"),
                &format!("RelArt {i}"),
            )
        })
        .collect();

    let first_pool = build_speed_dial_pool(
        &history_tracks,
        &[],
        &collections,
        &related_tracks,
        &[],
        0,
        &config,
    )
    .unwrap();
    assert_eq!(first_pool.kind, HomeSectionKind::SpeedDial);
    assert_eq!(first_pool.provenance, HomeSectionProvenance::LocalGenerated);
    assert_eq!(first_pool.items.len(), 27);
    let first_ids: Vec<String> = first_pool
        .items
        .iter()
        .map(|i| i.row.hit.dedup_key().1.to_owned())
        .collect();
    // Both distinct IDs with the same title survive ID-based deduplication.
    assert!(first_ids.contains(&"h_00".to_owned()));
    assert!(first_ids.contains(&"h_01".to_owned()));
    // First block of 9 enforces <= 2 per artist.
    let mut page_artists = std::collections::HashMap::<String, usize>::new();
    for item in &first_pool.items[..9] {
        if let SuggestionHit::Track(t) = &item.row.hit {
            *page_artists.entry(t.artists[0].clone()).or_default() += 1;
        }
    }
    assert!(page_artists.values().all(|&c| c <= 2));

    // Subsequent refresh with seed > 0 keeps the majority and swaps 3..=6 slots.
    let next_pool = build_speed_dial_pool(
        &history_tracks,
        &[],
        &collections,
        &related_tracks,
        &first_ids,
        77,
        &config,
    )
    .unwrap();
    let next_set: HashSet<String> = next_pool
        .items
        .iter()
        .map(|i| i.row.hit.dedup_key().1.to_owned())
        .collect();
    let first_set: HashSet<String> = first_ids.iter().cloned().collect();
    let replaced = first_set.difference(&next_set).count();
    assert!(
        (config.min_replace..=config.max_replace).contains(&replaced),
        "expected {}-{} replacements, got {replaced}",
        config.min_replace,
        config.max_replace
    );
}

#[test]
fn headerless_grid_or_three_row_carousel_classifies_as_speed_dial() {
    let items: Vec<HomeFeedItem> = (0..9)
        .map(|i| {
            HomeFeedItem::from(&crate::CatalogRow {
                hit: SuggestionHit::Track(track(&format!("h_{i}"), &format!("T{i}"), "A")),
                subtitle: None,
                credits_browse_id: None,
            })
        })
        .collect();
    assert_eq!(
        classify_section(
            None,
            None,
            true,
            None,
            HomeSectionPresentation::MultiRowHorizontalList,
            Some(3),
            &items,
        ),
        HomeSectionKind::SpeedDial
    );
    assert_eq!(
        classify_section(
            None,
            None,
            true,
            None,
            HomeSectionPresentation::Grid,
            None,
            &items,
        ),
        HomeSectionKind::SpeedDial
    );
}

#[test]
fn local_speed_dial_fallback_is_inserted_at_index_zero_in_original_and_initial_personalized() {
    let official = HomeFeedPage {
        chips: Vec::new(),
        sections: vec![HomeFeedSection {
            id: "ytm:videos".to_owned(),
            title: Some("Videos".to_owned()),
            subtitle: None,
            thumbnail: None,
            own: false,
            kind: HomeSectionKind::RecommendedVideos,
            presentation: HomeSectionPresentation::HorizontalCarousel,
            items_per_column: None,
            navigation: None,
            provenance: HomeSectionProvenance::Official,
            raw_renderer: None,
            items: vec![HomeFeedItem::from(&crate::CatalogRow {
                hit: SuggestionHit::Track(track("v1", "V1", "A")),
                subtitle: None,
                credits_browse_id: None,
            })],
        }],
        continuation: None,
        composition_mode: HomeCompositionMode::Original,
        stale: false,
    };
    let history: Vec<Track> = (0..9)
        .map(|i| track(&format!("h_{i}"), &format!("H{i}"), &format!("Art{i}")))
        .collect();
    let local_sd = build_speed_dial_pool(
        &history,
        &[],
        &[],
        &[],
        &[],
        0,
        &SpeedDialPoolConfig::default(),
    )
    .unwrap();

    for mode in [
        HomeCompositionMode::Original,
        HomeCompositionMode::Personalized,
    ] {
        let out = compose_home_feed(
            &official,
            vec![local_sd.clone()],
            &HashSet::new(),
            &HomeRotationConfig {
                mode,
                seed: 0,
                ..Default::default()
            },
        );
        assert_eq!(out.sections.len(), 2);
        assert_eq!(out.sections[0].kind, HomeSectionKind::SpeedDial);
        assert_eq!(out.sections[1].id, "ytm:videos");
    }
}

#[test]
fn speed_dial_pool_respects_cooldown_pins_and_shuffles_unpinned_on_refresh() {
    let config = SpeedDialPoolConfig::default();
    assert_eq!(config.min_replace, 6);
    assert_eq!(config.max_replace, 9);

    let history: Vec<Track> = (0..30)
        .map(|i| {
            track(
                &format!("h_{i:02}"),
                &format!("H{i}"),
                &format!("Art{}", i % 15),
            )
        })
        .collect();
    let related: Vec<Track> = (0..20)
        .map(|i| {
            track(
                &format!("r_{i:02}"),
                &format!("R{i}"),
                &format!("Rel{}", i % 10),
            )
        })
        .collect();
    let pinned = vec!["h_29".to_owned(), "r_19".to_owned()];

    let first = build_speed_dial_pool_with_state(
        &history,
        &[],
        &[],
        &related,
        &[],
        0,
        SpeedDialPoolState {
            cooldown_ids: &[],
            pinned_ids: &pinned,
        },
        &config,
    )
    .unwrap();
    let first_ids: Vec<String> = first
        .items
        .iter()
        .map(|i| i.row.hit.dedup_key().1.to_owned())
        .collect();
    assert_eq!(first_ids.len(), 27);
    assert_eq!(&first_ids[..2], ["h_29", "r_19"]);

    // Put 10 fresh IDs on cooldown; preferred fresh candidates should be used instead.
    let cooldown: Vec<String> = (18..28).map(|i| format!("h_{i:02}")).collect();
    let second = build_speed_dial_pool_with_state(
        &history,
        &[],
        &[],
        &related,
        &first_ids,
        42,
        SpeedDialPoolState {
            cooldown_ids: &cooldown,
            pinned_ids: &pinned,
        },
        &config,
    )
    .unwrap();
    let second_ids: Vec<String> = second
        .items
        .iter()
        .map(|i| i.row.hit.dedup_key().1.to_owned())
        .collect();
    // Pinned stay anchored at front and are never evicted.
    assert_eq!(&second_ids[..2], ["h_29", "r_19"]);
    // Replaced count sits in 6..=9 range.
    let first_set: HashSet<&String> = first_ids.iter().collect();
    let second_set: HashSet<&String> = second_ids.iter().collect();
    let replaced = first_set.difference(&second_set).count();
    assert!(
        (6..=9).contains(&replaced),
        "expected 6..=9 replaced, got {replaced}"
    );
    // Cooldown items stayed out because non-cooldown fresh candidates existed.
    for cid in &cooldown {
        if !first_ids.contains(cid) {
            assert!(!second_ids.contains(cid), "cooldown id {cid} leaked back");
        }
    }
    // Unpinned positions actually shuffled relative to first load.
    assert_ne!(&first_ids[2..], &second_ids[2..]);
}
