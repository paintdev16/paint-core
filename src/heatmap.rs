//! YouTube "Most replayed" heatmap graph and public like count via anonymous `WEB` `next`.
//!
//! Mirrors `grapedjuice/aeri`'s `src/heatmap.rs`: removes the natural listener drop-off
//! slope with pool-adjacent-violators (`falling_fit`) and interpolates smoothly via a
//! Fritsch–Carlson monotone cubic spline.

use std::time::Duration;

use reqwest::Client;
use serde_json::{Value, json};

const YOUTUBE: &str = "https://www.youtube.com";
const WEB_CLIENT_VERSION: &str = "2.20251120.01.00";
const WEB_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const KEEP_SLOPE: f32 = 0.15;
const PEAK_MIN: f32 = 0.03;

/// Reshaped "Most replayed" curve normalized to `0.0..=1.0`.
#[derive(Clone, Debug, PartialEq)]
pub struct Heatmap {
    pub points: Vec<f32>,
    pub secs: f32,
    /// Relative position (`0.0..=1.0`) of the standout replayed highlight, if any.
    pub peak: Option<f32>,
}

impl Heatmap {
    pub fn fits(&self, secs: f32) -> bool {
        (self.secs - secs).abs() <= (secs * 0.05).max(5.0)
    }

    /// Evaluates the curve smoothly at `t` in `0.0..=1.0` using a monotone cubic spline.
    pub fn at(&self, t: f32) -> f32 {
        let p = &self.points;
        let n = p.len();
        if n < 2 {
            return p.first().copied().unwrap_or(0.0);
        }
        let x = (t.clamp(0.0, 1.0) * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let i = (x as usize).min(n - 2);
        let u = x - i as f32;
        let slope = |k: usize| {
            let (a, b) = (p[k.saturating_sub(1)], p[(k + 1).min(n - 1)]);
            let (l, r) = (p[k] - a, b - p[k]);
            if l * r <= 0.0 {
                0.0
            } else {
                2.0 * l * r / (l + r)
            }
        };
        let (y0, y1, m0, m1) = (p[i], p[i + 1], slope(i), slope(i + 1));
        let (u2, u3) = (u * u, u * u * u);
        let y = (2.0 * u3 - 3.0 * u2 + 1.0) * y0
            + (u3 - 2.0 * u2 + u) * m0
            + (-2.0 * u3 + 3.0 * u2) * y1
            + (u3 - u2) * m1;
        y.clamp(0.0, 1.0)
    }
}

/// Public watch-page information returned from one anonymous `WEB` `next` request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WatchInfo {
    pub heatmap: Option<Heatmap>,
    pub likes: Option<u64>,
}

/// Fetches heatmap and public like count anonymously (leaves no account trace).
pub async fn fetch_watch_info(http: &Client, video_id: &str) -> Result<WatchInfo, String> {
    if !crate::is_youtube_video_id(video_id) {
        return Err("video_id inválido".into());
    }
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": WEB_CLIENT_VERSION,
                "hl": "en",
                "gl": "US"
            }
        },
        "videoId": video_id,
    });
    let mut resp = http
        .post(format!("{YOUTUBE}/youtubei/v1/next?prettyPrint=false"))
        .header("User-Agent", WEB_USER_AGENT)
        .header("Origin", YOUTUBE)
        .header("Referer", format!("{YOUTUBE}/"))
        .header("X-YouTube-Client-Name", "1")
        .header("X-YouTube-Client-Version", WEB_CLIENT_VERSION)
        .timeout(Duration::from_secs(10))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err("respuesta heatmap demasiado grande".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let json: Value = serde_json::from_slice(&bytes).map_err(|_| "JSON inválido".to_owned())?;
    Ok(parse_watch_info(&json))
}

pub fn parse_watch_info(v: &Value) -> WatchInfo {
    WatchInfo {
        heatmap: parse_heatmap(v),
        likes: parse_likes(v),
    }
}

fn find<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|c| find(c, key))),
        Value::Array(a) => a.iter().find_map(|c| find(c, key)),
        _ => None,
    }
}

fn parse_likes(v: &Value) -> Option<u64> {
    let button = &find(v, "segmentedLikeDislikeButtonViewModel")?["likeButtonViewModel"]["likeButtonViewModel"]
        ["toggleButtonViewModel"]["toggleButtonViewModel"]["defaultButtonViewModel"]["buttonViewModel"];
    if let Some(exact) = button["accessibilityText"].as_str().and_then(|s| {
        let digits: String = s
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit() || *c == ',')
            .filter(char::is_ascii_digit)
            .collect();
        digits.parse::<u64>().ok()
    }) {
        return Some(exact);
    }
    parse_short_count(button["title"].as_str()?)
}

fn parse_short_count(raw: &str) -> Option<u64> {
    let s = raw.trim().replace(',', "");
    if s.is_empty() {
        return None;
    }
    let (num, mult) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1_000.0),
        'M' | 'm' => (&s[..s.len() - 1], 1_000_000.0),
        'B' | 'b' => (&s[..s.len() - 1], 1_000_000_000.0),
        c if c.is_ascii_digit() => (s.as_str(), 1.0),
        _ => return None,
    };
    let val = num.parse::<f64>().ok()?;
    (val.is_finite() && val >= 0.0).then_some((val * mult).round() as u64)
}

fn parse_heatmap(v: &Value) -> Option<Heatmap> {
    let mutations = v["frameworkUpdates"]["entityBatchUpdate"]["mutations"].as_array()?;
    let list = mutations
        .iter()
        .map(|m| &m["payload"]["macroMarkersListEntity"]["markersList"])
        .find(|l| l["markerType"] == "MARKER_TYPE_HEATMAP")?;
    let num = |val: &Value| {
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
    };
    let markers = list["markers"].as_array()?;
    let raw: Vec<f32> = markers
        .iter()
        .map(|m| num(&m["intensityScoreNormalized"]).unwrap_or(0.0) as f32)
        .collect();
    let end_ms = markers
        .last()
        .and_then(|m| Some(num(&m["startMillis"])? + num(&m["durationMillis"])?))?;
    shape_heatmap(&raw, (end_ms / 1000.0) as f32)
}

fn shape_heatmap(raw: &[f32], secs: f32) -> Option<Heatmap> {
    let n = raw.len();
    if n < 8 || !secs.is_finite() || secs <= 0.0 || raw.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut y = raw.to_vec();
    let start = y[2].min(y[3]);
    y[..3].fill(start);
    let y: Vec<f32> = (0..n)
        .map(|i| (y[i.saturating_sub(1)] + 2.0 * y[i] + y[(i + 1).min(n - 1)]) / 4.0)
        .collect();
    let base = falling_fit(&y);
    let over: Vec<f32> = y.iter().zip(&base).map(|(a, b)| a - b).collect();
    let mixed: Vec<f32> = over
        .iter()
        .zip(&y)
        .map(|(o, a)| o + KEEP_SLOPE * a)
        .collect();
    let (lo, hi) = mixed
        .iter()
        .fold((f32::MAX, f32::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    let span = (hi - lo).max(0.15);
    let points = mixed.iter().map(|v| (v - lo) / span).collect();
    let peak = (0..n - 4)
        .max_by(|&a, &b| over[a].total_cmp(&over[b]))
        .filter(|&i| over[i] >= PEAK_MIN)
        .map(|i| (i as f32 + 0.5) / n as f32);
    Some(Heatmap { points, secs, peak })
}

fn falling_fit(y: &[f32]) -> Vec<f32> {
    let mut pools: Vec<(f32, usize)> = Vec::with_capacity(y.len());
    for &v in y {
        pools.push((v, 1));
        while let [.., (s0, c0), (s1, c1)] = pools[..] {
            if s0 / c0 as f32 >= s1 / c1 as f32 {
                break;
            }
            pools.pop();
            *pools.last_mut().expect("two pools") = (s0 + s1, c0 + c1);
        }
    }
    pools
        .iter()
        .flat_map(|&(s, c)| std::iter::repeat_n(s / c as f32, c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_highlight_peak_and_public_likes() {
        let mut raw = vec![0.5f32; 100];
        for (i, v) in raw.iter_mut().enumerate() {
            *v = (0.7 - i as f32 * 0.005).max(0.0);
        }
        raw[25] = 0.72;
        raw[26] = 0.78;
        raw[27] = 0.74;
        let markers: Vec<Value> = raw
            .iter()
            .enumerate()
            .map(|(i, v)| {
                json!({
                    "startMillis": (i as u64 * 2000).to_string(),
                    "durationMillis": "2000",
                    "intensityScoreNormalized": v
                })
            })
            .collect();
        let payload = json!({
            "frameworkUpdates": {
                "entityBatchUpdate": {
                    "mutations": [{
                        "payload": {
                            "macroMarkersListEntity": {
                                "markersList": {
                                    "markerType": "MARKER_TYPE_HEATMAP",
                                    "markers": markers
                                }
                            }
                        }
                    }]
                }
            },
            "contents": {
                "segmentedLikeDislikeButtonViewModel": {
                    "likeButtonViewModel": {
                        "likeButtonViewModel": {
                            "toggleButtonViewModel": {
                                "toggleButtonViewModel": {
                                    "defaultButtonViewModel": {
                                        "buttonViewModel": {
                                            "accessibilityText": "like this video along with 1,234,567 other people",
                                            "title": "1.2M"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let info = parse_watch_info(&payload);
        let h = info.heatmap.expect("heatmap");
        assert_eq!(h.points.len(), 100);
        assert!(h.fits(200.0) && !h.fits(260.0));
        let peak = h.peak.expect("peak");
        assert!((0.23..0.30).contains(&peak), "peak={peak}");
        assert!(h.at(0.265) > h.at(0.1));
        assert_eq!(info.likes, Some(1_234_567));
        assert_eq!(parse_short_count("6.9M"), Some(6_900_000));
    }
}
