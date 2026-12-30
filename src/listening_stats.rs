//! Local listening statistics derived from playback reported by the host app.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const MAX_STORE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_EVENTS: usize = 250_000;

/// One listening event supplied by a player after actual playback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ListeningEvent {
    pub video_id: String,
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub listened_seconds: u32,
    /// Unix timestamp in seconds, provided by the host application.
    pub played_at_unix: u64,
}

/// Summary over locally retained listening events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListeningSummary {
    pub event_count: usize,
    pub total_listened_seconds: u64,
    pub top_artists: Vec<(String, u64)>,
    pub top_tracks: Vec<(String, u64)>,
}

/// Persistent local history for user-created Recap-like summaries.
pub struct ListeningStatsStore {
    path: PathBuf,
    events: Mutex<Vec<ListeningEvent>>,
}

impl ListeningStatsStore {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_owned();
        let events = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() > MAX_STORE_BYTES => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "el historial supera 32 MiB",
                ));
            }
            Ok(_) => serde_json::from_slice(&std::fs::read(&path)?)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if events.len() > MAX_EVENTS
            || events.iter().any(|event: &ListeningEvent| {
                event.video_id.is_empty()
                    || event.video_id.len() > 512
                    || event.video_id.chars().any(char::is_control)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "el historial contiene eventos inválidos",
            ));
        }
        Ok(Self {
            path,
            events: Mutex::new(events),
        })
    }

    pub fn record(&self, event: ListeningEvent) -> io::Result<()> {
        if event.video_id.trim().is_empty()
            || event.video_id.len() > 512
            || event.video_id.chars().any(char::is_control)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ID de pista inválido",
            ));
        }
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if events.len() == MAX_EVENTS {
            events.remove(0);
        }
        events.push(event);
        self.persist(&events)
    }

    pub fn events(&self) -> Vec<ListeningEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Computes a summary for `[from_unix, until_unix)`.
    pub fn summarize(&self, from_unix: u64, until_unix: u64, limit: usize) -> ListeningSummary {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = events
            .iter()
            .filter(|event| event.played_at_unix >= from_unix && event.played_at_unix < until_unix);
        let mut summary = ListeningSummary::default();
        let mut artists = BTreeMap::<String, u64>::new();
        let mut tracks = BTreeMap::<String, u64>::new();
        for event in selected {
            summary.event_count += 1;
            summary.total_listened_seconds = summary
                .total_listened_seconds
                .saturating_add(u64::from(event.listened_seconds));
            let title = event
                .title
                .clone()
                .unwrap_or_else(|| event.video_id.clone());
            *tracks.entry(title).or_default() += 1;
            for artist in &event.artists {
                *artists.entry(artist.clone()).or_default() += 1;
            }
        }
        summary.top_artists = ranked(artists, limit);
        summary.top_tracks = ranked(tracks, limit);
        summary
    }

    pub fn clear(&self) -> io::Result<()> {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::mem::take(&mut *events);
        if let Err(error) = self.persist(&events) {
            *events = previous;
            return Err(error);
        }
        Ok(())
    }

    fn persist(&self, events: &[ListeningEvent]) -> io::Result<()> {
        if events.len() > MAX_EVENTS {
            return Err(io::Error::other("límite de eventos alcanzado"));
        }
        let bytes = serde_json::to_vec(events).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(io::Error::other("el historial supera 32 MiB"));
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&temporary)?;
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        if cfg!(windows) && self.path.exists() {
            std::fs::remove_file(&self.path)?;
        }
        std::fs::rename(temporary, &self.path)
    }
}

impl std::fmt::Debug for ListeningStatsStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ListeningStatsStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn ranked(map: BTreeMap<String, u64>, limit: usize) -> Vec<(String, u64)> {
    let mut entries: Vec<_> = map.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.truncate(limit.min(100));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, title: &str, artist: &str, at: u64) -> ListeningEvent {
        ListeningEvent {
            video_id: id.into(),
            title: Some(title.into()),
            artists: vec![artist.into()],
            listened_seconds: 90,
            played_at_unix: at,
        }
    }

    #[test]
    fn persistent_store_summarizes_range_and_ranks_ties_deterministically() {
        let path = std::env::temp_dir().join(format!("paint-stats-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ListeningStatsStore::open(&path).unwrap();
        store.record(event("v1", "A", "Artist", 10)).unwrap();
        store.record(event("v2", "B", "Artist", 20)).unwrap();
        store.record(event("v3", "C", "Other", 30)).unwrap();
        drop(store);
        let reopened = ListeningStatsStore::open(&path).unwrap();
        let summary = reopened.summarize(10, 30, 10);
        assert_eq!(summary.event_count, 2);
        assert_eq!(summary.total_listened_seconds, 180);
        assert_eq!(summary.top_artists[0], ("Artist".into(), 2));
        assert_eq!(summary.top_tracks.len(), 2);
        reopened.clear().unwrap();
        assert!(reopened.events().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_invalid_track_ids() {
        let path =
            std::env::temp_dir().join(format!("paint-stats-invalid-{}.json", std::process::id()));
        let store = ListeningStatsStore::open(path).unwrap();
        assert_eq!(
            store.record(event("\n", "x", "y", 0)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
