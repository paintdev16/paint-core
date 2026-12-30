use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::{
    AuthenticatedClient, Client, PersonalRadioContinuation, RadioChip, RadioContinuation,
    RadioTuning, Track,
};

use super::PlaybackEntry;

const PREFETCH_TRACKS: usize = 2;
const EMPTY_PAGE_DELAY: Duration = Duration::from_millis(400);
const SONG_VERSION_WAIT: Duration = Duration::from_millis(2500);

pub(super) type AuthClientProvider =
    Arc<dyn Fn() -> Option<Arc<AuthenticatedClient>> + Send + Sync>;

pub(super) type RadioLoader = Arc<
    dyn Fn(RadioRequest) -> Pin<Box<dyn Future<Output = Result<RadioBatch, String>> + Send>>
        + Send
        + Sync,
>;

pub(super) enum RadioCursor {
    Public(RadioContinuation),
    Auth {
        cursor: PersonalRadioContinuation,
        auth: Arc<AuthenticatedClient>,
    },
}

impl RadioCursor {
    fn dedup_key(&self) -> String {
        match self {
            Self::Public(cursor) => format!("pub:{}", cursor.dedup_key()),
            Self::Auth { cursor, .. } => format!("auth:{}", cursor.dedup_key()),
        }
    }
}

pub(super) enum RadioRequest {
    First { seed: String, mix: Option<String> },
    Next(RadioCursor),
}

pub(super) struct RadioBatch {
    pub(super) tracks: Vec<Track>,
    pub(super) chips: Vec<RadioChip>,
    pub(super) continuation: Option<RadioCursor>,
}

pub(super) fn loader(client: Arc<Client>) -> RadioLoader {
    Arc::new(move |request| {
        let client = Arc::clone(&client);
        Box::pin(async move {
            match request {
                RadioRequest::First { seed, mix } => {
                    let page = match mix.as_deref() {
                        Some(mix_id) => client.radio_from_playlist(mix_id).await,
                        None => client.radio(&seed).await,
                    }
                    .map_err(|error| error.to_string())?;
                    Ok(RadioBatch {
                        tracks: page.tracks,
                        chips: page.chips,
                        continuation: page.continuation.map(RadioCursor::Public),
                    })
                }
                RadioRequest::Next(cursor) => fetch_next_radio(client, cursor).await,
            }
        })
    })
}

pub(super) fn loader_with_auth(
    client: Arc<Client>,
    auth_provider: AuthClientProvider,
) -> RadioLoader {
    Arc::new(move |request| {
        let client = Arc::clone(&client);
        let auth_provider = Arc::clone(&auth_provider);
        match request {
            RadioRequest::First { seed, mix } => {
                let maybe_auth = auth_provider();
                Box::pin(fetch_first_radio(client, maybe_auth, seed, mix))
            }
            RadioRequest::Next(cursor) => Box::pin(fetch_next_radio(client, cursor)),
        }
    })
}

async fn fetch_next_radio(client: Arc<Client>, cursor: RadioCursor) -> Result<RadioBatch, String> {
    match cursor {
        RadioCursor::Public(cursor) => {
            let page = client
                .radio_next(&cursor)
                .await
                .map_err(|error| error.to_string())?;
            Ok(RadioBatch {
                tracks: page.tracks,
                chips: page.chips,
                continuation: page.continuation.map(RadioCursor::Public),
            })
        }
        RadioCursor::Auth { cursor, auth } => {
            let page = auth
                .next_personal_radio(&cursor)
                .await
                .map_err(|error| error.to_string())?;
            Ok(RadioBatch {
                tracks: page.tracks,
                chips: page.chips,
                continuation: page
                    .continuation
                    .map(|next| RadioCursor::Auth { cursor: next, auth }),
            })
        }
    }
}

async fn fetch_first_radio(
    client: Arc<Client>,
    maybe_auth: Option<Arc<AuthenticatedClient>>,
    seed: String,
    mix: Option<String>,
) -> Result<RadioBatch, String> {
    let from = if mix.is_none() {
        song_version_seed(Arc::clone(&client), seed.clone()).await
    } else {
        seed.clone()
    };
    if let Some(auth) = maybe_auth {
        let auth_result = match &mix {
            Some(mix_id) => auth.personal_radio_from_playlist(mix_id).await,
            None => auth.personal_radio(&from, RadioTuning::default()).await,
        };
        if let Ok(mut page) = auth_result {
            page.tracks
                .retain(|track| track.video_id != from && track.video_id != seed);
            if !page.tracks.is_empty() {
                return Ok(RadioBatch {
                    tracks: page.tracks,
                    chips: page.chips,
                    continuation: page
                        .continuation
                        .map(|cursor| RadioCursor::Auth { cursor, auth }),
                });
            }
        }
    }
    let mut page = match &mix {
        Some(mix_id) => client.radio_from_playlist(mix_id).await,
        None => client.radio(&from).await,
    }
    .map_err(|error| error.to_string())?;
    page.tracks
        .retain(|track| track.video_id != from && track.video_id != seed);
    Ok(RadioBatch {
        tracks: page.tracks,
        chips: page.chips,
        continuation: page.continuation.map(RadioCursor::Public),
    })
}

async fn song_version_seed(client: Arc<Client>, seed: String) -> String {
    let result = tokio::time::timeout(SONG_VERSION_WAIT, client.track_versions(&seed)).await;
    if let Ok(Ok(versions)) = result
        && let Some(audio) = [Some(versions.selected), versions.counterpart]
            .into_iter()
            .flatten()
            .find(|v| {
                v.kind == crate::TrackVersionKind::Audio
                    && crate::is_youtube_video_id(&v.track.video_id)
            })
    {
        return audio.track.video_id;
    }
    seed
}

#[derive(Default)]
pub(super) struct RadioQueue {
    loader: Option<RadioLoader>,
    mix: Option<Mix>,
}

struct Mix {
    seed: String,
    active_mix: Option<String>,
    chips: Vec<RadioChip>,
    entries: VecDeque<PlaybackEntry>,
    seen: HashSet<String>,
    cursor_keys: HashSet<String>,
    next: Option<RadioRequest>,
    job: Option<JoinHandle<Result<RadioBatch, String>>>,
    next_after: Option<Instant>,
}

impl Drop for Mix {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
}

impl RadioQueue {
    pub(super) fn set_loader(&mut self, loader: Option<RadioLoader>) {
        self.clear();
        self.loader = loader;
    }

    pub(super) fn enabled(&self) -> bool {
        self.loader.is_some()
    }

    pub(super) fn clear(&mut self) {
        self.mix = None;
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = &PlaybackEntry> {
        self.mix.iter().flat_map(|mix| &mix.entries)
    }

    pub(super) fn chips(&self) -> Vec<RadioChip> {
        self.mix
            .as_ref()
            .map(|mix| mix.chips.clone())
            .unwrap_or_default()
    }

    pub(super) fn active_mix(&self) -> Option<String> {
        self.mix.as_ref().and_then(|mix| mix.active_mix.clone())
    }

    pub(super) fn set_mix(&mut self, mix_id: Option<String>) {
        let Some(mix) = &mut self.mix else {
            return;
        };
        if let Some(job) = mix.job.take() {
            job.abort();
        }
        let cleaned = mix_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        let is_default_chip = cleaned
            .as_deref()
            .is_some_and(|id| !crate::parser::is_chip_mix(id));
        let request_mix = if is_default_chip {
            None
        } else {
            cleaned.clone()
        };
        mix.active_mix = request_mix.clone();
        if let Some(selected_id) = cleaned.as_deref() {
            for chip in &mut mix.chips {
                chip.selected = chip.mix == selected_id;
            }
        } else {
            for chip in &mut mix.chips {
                chip.selected = !crate::parser::is_chip_mix(&chip.mix);
            }
        }
        mix.entries.clear();
        mix.seen = HashSet::from([mix.seed.clone()]);
        mix.cursor_keys.clear();
        mix.next_after = None;
        mix.next = Some(RadioRequest::First {
            seed: mix.seed.clone(),
            mix: request_mix,
        });
    }

    pub(super) fn front(&self) -> Option<&PlaybackEntry> {
        self.mix.as_ref()?.entries.front()
    }

    pub(super) fn pop_front(&mut self) -> Option<PlaybackEntry> {
        self.mix.as_mut()?.entries.pop_front()
    }

    pub(super) fn return_to_front(&mut self, entry: PlaybackEntry) {
        if let Some(mix) = &mut self.mix {
            mix.entries.push_front(entry);
        }
    }

    pub(super) fn exclude(&mut self, id: &str) {
        if let Some(mix) = &mut self.mix {
            mix.seen.insert(id.to_owned());
            mix.entries.retain(|entry| entry.video_id != id);
        }
    }

    pub(super) fn is_loading(&self) -> bool {
        self.mix
            .as_ref()
            .is_some_and(|mix| mix.job.is_some() || mix.next_after.is_some())
    }

    pub(super) fn start(&mut self, seed: Option<&str>) {
        let Some(loader) = &self.loader else {
            return;
        };
        if self.mix.is_none() {
            let Some(seed) = seed else {
                return;
            };
            self.mix = Some(Mix {
                seed: seed.to_owned(),
                active_mix: None,
                chips: Vec::new(),
                entries: VecDeque::new(),
                seen: HashSet::from([seed.to_owned()]),
                cursor_keys: HashSet::new(),
                next: Some(RadioRequest::First {
                    seed: seed.to_owned(),
                    mix: None,
                }),
                job: None,
                next_after: None,
            });
        }
        let mix = self.mix.as_mut().expect("mix initialized");
        if mix.job.is_none()
            && mix.entries.len() <= PREFETCH_TRACKS
            && mix.next_after.is_none_or(|after| Instant::now() >= after)
            && let Some(request) = mix.next.take()
        {
            mix.next_after = None;
            mix.job = Some(tokio::spawn(loader(request)));
        }
    }

    pub(super) async fn poll(
        &mut self,
        next_id: &AtomicU64,
        excluded: impl Fn(&str) -> bool,
    ) -> Option<(String, String)> {
        let mix = self.mix.as_mut()?;
        if !mix.job.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        let job = mix.job.take().expect("finished radio request");
        let batch = match job
            .await
            .map_err(|error| error.to_string())
            .and_then(|batch| batch)
        {
            Ok(batch) => batch,
            Err(message) => return Some((mix.seed.clone(), message)),
        };
        if !batch.chips.is_empty() {
            mix.chips = batch.chips;
        }
        if let Some(active_mix) = mix.active_mix.as_deref() {
            for chip in &mut mix.chips {
                chip.selected = chip.mix == active_mix;
            }
        }
        let previous_len = mix.entries.len();
        mix.entries
            .extend(batch.tracks.into_iter().filter_map(|track| {
                let id = &track.video_id;
                if !crate::is_youtube_video_id(id) || !mix.seen.insert(id.clone()) || excluded(id) {
                    return None;
                }
                Some(PlaybackEntry::from_track(
                    next_id.fetch_add(1, Ordering::Relaxed),
                    track,
                ))
            }));
        if let Some(cursor) = batch.continuation {
            let key = cursor.dedup_key();
            if mix.cursor_keys.insert(key) {
                mix.next = Some(RadioRequest::Next(cursor));
                if mix.entries.len() == previous_len {
                    mix.next_after = Some(Instant::now() + EMPTY_PAGE_DELAY);
                }
            }
        }
        None
    }
}
