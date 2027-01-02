//! Thumbnail selection, CDN URL upgrading, and 1:1 square crop helpers (modeled on Aeri).

use reqwest::Url;

use crate::{TrackThumbnail, is_youtube_video_id};

/// Pixel rectangle for a centered 1:1 square crop inside a thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SquareCrop {
    pub x: u32,
    pub y: u32,
    pub size: u32,
}

/// Computes the centered 1:1 square crop rectangle for a thumbnail of `(width, height)`.
///
/// For 4:3 letterboxed YouTube video thumbnails (`480x360`, `640x480`, etc.), strips
/// the horizontal black bars (leaving the inner 16:9 height `width * 9 / 16`) before
/// centering the square crop so neither artwork rendering nor accent extraction picks
/// up black borders.
pub fn square_crop_px(width: u32, height: u32) -> SquareCrop {
    if width == 0 || height == 0 {
        return SquareCrop {
            x: 0,
            y: 0,
            size: 0,
        };
    }
    let is_letterboxed_4_3 =
        width > height && (width as u64 * 3).abs_diff(height as u64 * 4) <= (width as u64 / 10);
    let usable_height = if is_letterboxed_4_3 {
        ((width as u64 * 9) / 16) as u32
    } else {
        height
    }
    .min(height)
    .max(1);

    let size = width.min(usable_height);
    let x = (width - size) / 2;
    let y = (height - size) / 2;
    SquareCrop { x, y, size }
}

fn effective_square_size(thumbnail: &TrackThumbnail) -> u32 {
    match (thumbnail.width, thumbnail.height) {
        (Some(w), Some(h)) => square_crop_px(w, h).size,
        (Some(w), None) => w,
        (None, Some(h)) => h,
        (None, None) => 0,
    }
}

fn aspect_penalty(thumbnail: &TrackThumbnail) -> u32 {
    match (thumbnail.width, thumbnail.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let (long, short) = (w.max(h) as u64, w.min(h) as u64);
            ((long * 1000) / short).saturating_sub(1000) as u32
        }
        _ => u32::MAX / 2,
    }
}

/// Selects the thumbnail whose useful square crop size best matches `target_px`.
///
/// Prefers the smallest thumbnail meeting `target_px` (breaking ties by closer-to-square
/// aspect ratio). If none reaches `target_px`, returns the largest useful thumbnail.
pub fn pick_thumbnail(thumbnails: &[TrackThumbnail], target_px: u32) -> Option<&TrackThumbnail> {
    let valid: Vec<(usize, &TrackThumbnail)> = thumbnails
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.url.trim().is_empty())
        .collect();
    if valid.is_empty() {
        return None;
    }

    let meeting = valid
        .iter()
        .copied()
        .filter(|(_, t)| {
            let size = effective_square_size(t);
            size > 0 && size >= target_px
        })
        .min_by_key(|(idx, t)| (effective_square_size(t), aspect_penalty(t), *idx));
    if let Some((_, best)) = meeting {
        return Some(best);
    }

    valid
        .into_iter()
        .max_by_key(|(idx, t)| {
            (
                effective_square_size(t),
                std::cmp::Reverse(aspect_penalty(t)),
                *idx,
            )
        })
        .map(|(_, best)| best)
}

fn is_google_image_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "googleusercontent.com"
        || host.ends_with(".googleusercontent.com")
        || host == "ggpht.com"
        || host.ends_with(".ggpht.com")
}

/// Rewrites Google image CDN URLs (`googleusercontent.com` / `ggpht.com`) to request `px`.
///
/// When `wide` is `false` (square cover/avatar), preserves the `-p` smart-square-crop
/// flag if the original URL already carried it. Non-Google URLs and URLs without a
/// sizing suffix are returned unchanged.
pub fn upgrade_thumbnail_url(url: &str, px: u32, wide: bool) -> String {
    if px == 0 {
        return url.to_owned();
    }
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return url.to_owned();
    }
    if !parsed.host_str().is_some_and(is_google_image_host) {
        return url.to_owned();
    }

    let path = parsed.path().to_owned();
    let Some(last_slash) = path.rfind('/') else {
        return url.to_owned();
    };
    let tail = &path[last_slash + 1..];
    let Some(eq_rel) = tail.rfind('=') else {
        return url.to_owned();
    };
    let eq_abs = last_slash + 1 + eq_rel;
    let params = &path[eq_abs + 1..];
    let has_crop_p = params.split('-').any(|flag| flag == "p");

    let new_params = if wide {
        format!("w{px}-l90-rj")
    } else if has_crop_p {
        format!("w{px}-h{px}-p-l90-rj")
    } else {
        format!("w{px}-h{px}-l90-rj")
    };

    let mut new_path = String::with_capacity(eq_abs + 1 + new_params.len());
    new_path.push_str(&path[..eq_abs + 1]);
    new_path.push_str(&new_params);
    parsed.set_path(&new_path);
    parsed.into()
}

fn is_ytimg_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "i.ytimg.com"
        || host == "img.youtube.com"
        || (host.starts_with('i')
            && host.ends_with(".ytimg.com")
            && host[1..host.len() - ".ytimg.com".len()]
                .chars()
                .all(|c| c.is_ascii_digit()))
}

/// Converts a YouTube thumbnail URL (`i.ytimg.com/vi/<id>/...`) into its
/// `maxresdefault.jpg` counterpart. Returns `None` for non-ytimg URLs or invalid IDs.
pub fn ytimg_max_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.host_str().is_some_and(is_ytimg_host) {
        return None;
    }
    let mut segments = parsed.path_segments()?;
    let prefix = segments.next()?;
    if prefix != "vi" && prefix != "vi_webp" {
        return None;
    }
    let video_id = segments.next()?;
    let _filename = segments.next()?;
    if !is_youtube_video_id(video_id) {
        return None;
    }
    Some(format!(
        "https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg"
    ))
}

/// Builds an ordered, deduplicated list of cover URL candidates:
/// `[maxresdefault (if ytimg), upgraded_url, original_url]`.
///
/// Clients can attempt each candidate in order and fall back on HTTP 404.
pub fn cover_candidate_urls(thumbnails: &[TrackThumbnail], target_px: u32) -> Vec<String> {
    let mut out = Vec::new();
    let push_unique = |list: &mut Vec<String>, candidate: String| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !list.iter().any(|existing| existing == trimmed) {
            list.push(trimmed.to_owned());
        }
    };

    if let Some(max_url) = thumbnails.iter().find_map(|t| ytimg_max_url(&t.url)) {
        push_unique(&mut out, max_url);
    }

    if let Some(picked) = pick_thumbnail(thumbnails, target_px) {
        let upgraded = upgrade_thumbnail_url(&picked.url, target_px, false);
        push_unique(&mut out, upgraded);
        push_unique(&mut out, picked.url.clone());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumb(url: &str, width: Option<u32>, height: Option<u32>) -> TrackThumbnail {
        TrackThumbnail {
            url: url.to_owned(),
            width,
            height,
        }
    }

    #[test]
    fn square_crop_removes_4_3_letterbox_bars_and_centers_other_ratios() {
        assert_eq!(
            square_crop_px(480, 360),
            SquareCrop {
                x: 105,
                y: 45,
                size: 270
            }
        );
        assert_eq!(
            square_crop_px(640, 480),
            SquareCrop {
                x: 140,
                y: 60,
                size: 360
            }
        );
        assert_eq!(
            square_crop_px(1280, 720),
            SquareCrop {
                x: 280,
                y: 0,
                size: 720
            }
        );
        assert_eq!(
            square_crop_px(544, 544),
            SquareCrop {
                x: 0,
                y: 0,
                size: 544
            }
        );
        assert_eq!(
            square_crop_px(600, 800),
            SquareCrop {
                x: 0,
                y: 100,
                size: 600
            }
        );
        assert_eq!(
            square_crop_px(0, 100),
            SquareCrop {
                x: 0,
                y: 0,
                size: 0
            }
        );
    }

    #[test]
    fn pick_thumbnail_uses_useful_square_crop_size() {
        let items = vec![
            // 480x360 letterboxed -> useful square crop is 270px (too small for 300px target)
            thumb(
                "https://i.ytimg.com/vi/Kr4EQDVETuA/hqdefault.jpg",
                Some(480),
                Some(360),
            ),
            // 320x320 square -> useful square crop is 320px (meets 300px target!)
            thumb(
                "https://lh3.googleusercontent.com/abc=w320-h320-l90-rj",
                Some(320),
                Some(320),
            ),
            // 544x544 square -> larger than needed when 320px suffices
            thumb(
                "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj",
                Some(544),
                Some(544),
            ),
        ];
        assert_eq!(
            pick_thumbnail(&items, 300).map(|t| t.url.as_str()),
            Some("https://lh3.googleusercontent.com/abc=w320-h320-l90-rj")
        );
        assert_eq!(
            pick_thumbnail(&items, 512).map(|t| t.url.as_str()),
            Some("https://lh3.googleusercontent.com/abc=w544-h544-l90-rj")
        );
        // When nothing meets target_px, picks the largest useful square crop.
        assert_eq!(
            pick_thumbnail(&items, 1024).map(|t| t.url.as_str()),
            Some("https://lh3.googleusercontent.com/abc=w544-h544-l90-rj")
        );
        assert!(pick_thumbnail(&[], 300).is_none());
    }

    #[test]
    fn upgrade_thumbnail_url_rewrites_google_hosts_and_preserves_p_flag() {
        assert_eq!(
            upgrade_thumbnail_url(
                "https://lh3.googleusercontent.com/abc=w120-h120-p-l90-rj",
                544,
                false
            ),
            "https://lh3.googleusercontent.com/abc=w544-h544-p-l90-rj"
        );
        assert_eq!(
            upgrade_thumbnail_url(
                "https://lh3.googleusercontent.com/abc=w60-h60-l90-rj",
                544,
                false
            ),
            "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj"
        );
        assert_eq!(
            upgrade_thumbnail_url(
                "https://yt3.ggpht.com/avatar=s176-c-k-c0x00ffffff-no-rj",
                800,
                false
            ),
            "https://yt3.ggpht.com/avatar=w800-h800-l90-rj"
        );
        assert_eq!(
            upgrade_thumbnail_url(
                "https://lh3.googleusercontent.com/abc=w120-h120-p-l90-rj",
                1280,
                true
            ),
            "https://lh3.googleusercontent.com/abc=w1280-l90-rj"
        );
        // Non-Google or spoofed host must stay untouched.
        let spoofed = "https://googleusercontent.com.evil.example/abc=w60-h60-l90-rj";
        assert_eq!(upgrade_thumbnail_url(spoofed, 544, false), spoofed);
        // Query string is preserved.
        assert_eq!(
            upgrade_thumbnail_url(
                "https://lh3.googleusercontent.com/abc=w60-h60-p-l90-rj?foo=1",
                512,
                false
            ),
            "https://lh3.googleusercontent.com/abc=w512-h512-p-l90-rj?foo=1"
        );
    }

    #[test]
    fn ytimg_max_url_and_cover_candidate_urls_order_properly() {
        assert_eq!(
            ytimg_max_url("https://i.ytimg.com/vi/Kr4EQDVETuA/hqdefault.jpg?sqp=1"),
            Some("https://i.ytimg.com/vi/Kr4EQDVETuA/maxresdefault.jpg".to_owned())
        );
        assert_eq!(
            ytimg_max_url("https://i9.ytimg.com/vi_webp/Kr4EQDVETuA/sddefault.webp"),
            Some("https://i.ytimg.com/vi/Kr4EQDVETuA/maxresdefault.jpg".to_owned())
        );
        assert_eq!(
            ytimg_max_url("https://lh3.googleusercontent.com/abc=w544-h544-l90-rj"),
            None
        );

        let yt_thumbs = vec![thumb(
            "https://i.ytimg.com/vi/Kr4EQDVETuA/hqdefault.jpg",
            Some(480),
            Some(360),
        )];
        assert_eq!(
            cover_candidate_urls(&yt_thumbs, 544),
            vec![
                "https://i.ytimg.com/vi/Kr4EQDVETuA/maxresdefault.jpg",
                "https://i.ytimg.com/vi/Kr4EQDVETuA/hqdefault.jpg",
            ]
        );

        let google_thumbs = vec![thumb(
            "https://lh3.googleusercontent.com/abc=w120-h120-p-l90-rj",
            Some(120),
            Some(120),
        )];
        assert_eq!(
            cover_candidate_urls(&google_thumbs, 544),
            vec![
                "https://lh3.googleusercontent.com/abc=w544-h544-p-l90-rj",
                "https://lh3.googleusercontent.com/abc=w120-h120-p-l90-rj",
            ]
        );
    }
}
