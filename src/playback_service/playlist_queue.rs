use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use rand::seq::SliceRandom;
use tokio::task::JoinHandle;

use super::{PlaybackEntry, PlaylistBatch, PlaylistLoader, PlaylistRequest};
use crate::Track;

const PREFETCH_TRACKS: usize = 8;

#[derive(Default)]
pub(super) struct PendingQueue {
    items: VecDeque<PendingItem>,
    reserved: Option<u64>,
    shuffle_enabled: bool,
    shuffled: Option<VecDeque<PlaybackEntry>>,
    priority_sequence: u64,
}

enum PendingItem {
    Track {
        entry: PlaybackEntry,
        priority: Option<u64>,
    },
    Playlist(PlaylistSlot),
}

struct PlaylistSlot {
    id: String,
    loader: PlaylistLoader,
    priority: Option<u64>,
    request: PlaylistRequest,
    cursors: HashSet<String>,
    job: Option<JoinHandle<Result<PlaylistBatch, String>>>,
    has_tracks: bool,
}

impl PlaylistSlot {
    fn new(id: String, loader: PlaylistLoader, priority: Option<u64>) -> Self {
        Self {
            request: PlaylistRequest::First(id.clone()),
            id,
            loader,
            priority,
            cursors: HashSet::new(),
            job: None,
            has_tracks: false,
        }
    }

    fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
}

impl Drop for PlaylistSlot {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl PendingQueue {
    pub(super) fn replace_tracks(&mut self, entries: impl IntoIterator<Item = PlaybackEntry>) {
        self.items.clear();
        self.reserved = None;
        self.refill(entries);
        if self.shuffle_enabled {
            self.shuffled = Some(self.entries().cloned().collect());
        }
    }

    pub(super) fn refill(&mut self, entries: impl IntoIterator<Item = PlaybackEntry>) {
        self.shuffled = None;
        self.items
            .extend(entries.into_iter().map(|entry| PendingItem::Track {
                entry,
                priority: None,
            }));
    }

    pub(super) fn push_back(&mut self, entry: PlaybackEntry) {
        if let Some(shuffled) = &mut self.shuffled {
            let priority_ids: HashSet<_> = self
                .items
                .iter()
                .filter_map(|item| match item {
                    PendingItem::Track {
                        entry,
                        priority: Some(_),
                    } => Some(entry.id),
                    _ => None,
                })
                .collect();
            let first_ordinary = shuffled
                .iter()
                .rposition(|entry| priority_ids.contains(&entry.id))
                .map_or(0, |index| index + 1);
            let position = rand::random_range(first_ordinary..=shuffled.len());
            shuffled.insert(position, entry.clone());
        }
        self.items.push_back(PendingItem::Track {
            entry,
            priority: None,
        });
    }

    pub(super) fn push_front(&mut self, entry: PlaybackEntry) {
        self.priority_sequence += 1;
        if let Some(shuffled) = &mut self.shuffled {
            shuffled.push_front(entry.clone());
        }
        self.items.push_front(PendingItem::Track {
            entry,
            priority: Some(self.priority_sequence),
        });
    }

    pub(super) fn push_playlist(&mut self, id: String, loader: PlaylistLoader) {
        self.shuffled = None;
        self.items
            .push_back(PendingItem::Playlist(PlaylistSlot::new(id, loader, None)));
    }

    pub(super) fn push_playlist_front(&mut self, id: String, loader: PlaylistLoader) {
        self.priority_sequence += 1;
        self.cancel_loads();
        self.shuffled = None;
        self.items
            .push_front(PendingItem::Playlist(PlaylistSlot::new(
                id,
                loader,
                Some(self.priority_sequence),
            )));
    }

    pub(super) fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle_enabled != enabled {
            self.shuffle_enabled = enabled;
            self.shuffled = None;
        }
    }

    pub(super) fn shuffle_enabled(&self) -> bool {
        self.shuffle_enabled
    }

    pub(super) fn shuffle_preparing(&self) -> bool {
        self.shuffle_enabled && self.playlist_ids().next().is_some()
    }

    pub(super) fn update_shuffle(&mut self) {
        if !self.shuffle_enabled || self.shuffled.is_some() || self.shuffle_preparing() {
            return;
        }
        let mut priority = VecDeque::new();
        let mut ordinary = Vec::new();
        for item in &self.items {
            match item {
                PendingItem::Track {
                    entry,
                    priority: Some(_),
                } => priority.push_back(entry.clone()),
                PendingItem::Track {
                    entry,
                    priority: None,
                } => ordinary.push(entry.clone()),
                PendingItem::Playlist(_) => {
                    unreachable!("playlist pages were resolved before shuffling")
                }
            }
        }
        ordinary.shuffle(&mut rand::rng());
        priority.extend(ordinary);
        self.shuffled = Some(priority);
    }

    pub(super) fn reserve_next(&mut self) -> Option<PlaybackEntry> {
        let entry = self.next_entry()?;
        self.reserved = Some(entry.id);
        Some(entry)
    }

    pub(super) fn finish_reservation(&mut self) {
        if let Some(id) = self.reserved.take() {
            self.remove(id);
        }
    }

    pub(super) fn release_reservation(&mut self) {
        self.reserved = None;
    }

    pub(super) fn pop_front(&mut self) -> Option<PlaybackEntry> {
        let entry = self.next_entry()?;
        self.remove(entry.id);
        Some(entry)
    }

    fn next_entry(&mut self) -> Option<PlaybackEntry> {
        if self.reserved.is_some() {
            return None;
        }
        self.update_shuffle();
        if let Some(shuffled) = &self.shuffled {
            return shuffled.front().cloned();
        }
        match self.items.front()? {
            PendingItem::Track { entry, priority }
                if !self.shuffle_enabled || priority.is_some() =>
            {
                Some(entry.clone())
            }
            _ => None,
        }
    }

    pub(super) fn contains(&self, id: u64) -> bool {
        self.track_index(id).is_some()
    }

    pub(super) fn remove(&mut self, id: u64) -> bool {
        let Some(index) = self.track_index(id) else {
            return false;
        };
        self.items.remove(index);
        if let Some(shuffled) = &mut self.shuffled {
            shuffled.retain(|entry| entry.id != id);
        }
        true
    }

    pub(super) fn move_before(&mut self, id: u64, before: Option<u64>) -> bool {
        let Some(from) = self.track_index(id) else {
            return false;
        };
        let to = match before {
            Some(anchor) => {
                let Some(index) = self.track_index(anchor) else {
                    return false;
                };
                index
            }
            None => self.items.len(),
        };
        let moved = move_item(&mut self.items, from, to);
        let shuffled_move = if let Some(shuffled) = &mut self.shuffled {
            let from = shuffled
                .iter()
                .position(|entry| entry.id == id)
                .expect("track present in projection");
            let to = before.map_or(shuffled.len(), |anchor| {
                shuffled
                    .iter()
                    .position(|entry| entry.id == anchor)
                    .expect("anchor present in projection")
            });
            move_item(shuffled, from, to) != from
        } else {
            false
        };
        if (moved != from || shuffled_move)
            && let PendingItem::Track { priority, .. } = &mut self.items[moved]
        {
            *priority = None;
        }
        true
    }

    fn track_index(&self, id: u64) -> Option<usize> {
        self.items
            .iter()
            .position(|item| matches!(item, PendingItem::Track { entry, .. } if entry.id == id))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn priority_sequence(&self) -> u64 {
        self.priority_sequence
    }

    pub(super) fn front_priority(&self) -> Option<u64> {
        if let Some(shuffled) = &self.shuffled {
            return self.priority_of(shuffled.front()?.id);
        }
        match self.items.front() {
            Some(PendingItem::Track { priority, .. }) => *priority,
            Some(PendingItem::Playlist(slot)) => slot.priority,
            None => None,
        }
    }

    pub(super) fn priority_of(&self, id: u64) -> Option<u64> {
        match self.items.get(self.track_index(id)?)? {
            PendingItem::Track { priority, .. } => *priority,
            PendingItem::Playlist(_) => None,
        }
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = &PlaybackEntry> {
        let original = self
            .shuffled
            .is_none()
            .then(|| self.items.iter())
            .into_iter()
            .flatten()
            .filter_map(|item| match item {
                PendingItem::Track { entry, .. } => Some(entry),
                PendingItem::Playlist(_) => None,
            });
        self.shuffled
            .iter()
            .flatten()
            .chain(original)
            .filter(|entry| Some(entry.id) != self.reserved)
    }

    pub(super) fn playlist_ids(&self) -> impl Iterator<Item = &str> {
        self.items.iter().filter_map(|item| match item {
            PendingItem::Playlist(slot) => Some(slot.id.as_str()),
            PendingItem::Track { .. } => None,
        })
    }

    pub(super) fn cancel_loads(&mut self) {
        for item in &mut self.items {
            if let PendingItem::Playlist(slot) = item {
                slot.cancel();
            }
        }
    }

    pub(super) async fn poll(&mut self, next_id: &AtomicU64) -> Option<(String, String)> {
        let prefetch = if self.shuffle_enabled {
            self.items.len()
        } else {
            PREFETCH_TRACKS + 1 + usize::from(self.reserved.is_some())
        };
        let index = self
            .items
            .iter()
            .take(prefetch)
            .position(|item| matches!(item, PendingItem::Playlist(_)))?;
        let PendingItem::Playlist(slot) = &mut self.items[index] else {
            unreachable!("the index was found by playlist position")
        };
        match &slot.job {
            None => {
                let future = (slot.loader)(slot.request.clone());
                slot.job = Some(tokio::spawn(future));
                return None;
            }
            Some(job) if !job.is_finished() => return None,
            Some(_) => {}
        }

        let result = slot
            .job
            .take()
            .expect("job has finished")
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
        let mut batch = match result {
            Ok(batch) => batch,
            Err(message) => {
                let id = slot.id.clone();
                self.items.remove(index);
                return Some((id, message));
            }
        };

        batch
            .tracks
            .retain(|track| crate::is_youtube_video_id(&track.video_id));
        let priority = slot.priority;
        slot.has_tracks |= !batch.tracks.is_empty();
        let (has_next, error) = match batch.continuation {
            Some(cursor) if slot.cursors.insert(cursor.0.clone()) => {
                slot.request = PlaylistRequest::Next(cursor);
                (true, None)
            }
            Some(_) => (false, Some("la playlist repitió un cursor de paginación")),
            None if !slot.has_tracks => {
                (false, Some("la playlist no contiene pistas reproducibles"))
            }
            None => (false, None),
        };
        let error = error.map(|message| (slot.id.clone(), message.to_owned()));
        if !has_next {
            self.items.remove(index);
        }
        self.insert_tracks(index, batch.tracks, next_id, priority);
        error
    }

    fn insert_tracks(
        &mut self,
        index: usize,
        tracks: Vec<Track>,
        next_id: &AtomicU64,
        priority: Option<u64>,
    ) {
        let mut tail = self.items.split_off(index);
        self.items
            .extend(tracks.into_iter().map(|track| PendingItem::Track {
                entry: PlaybackEntry::from_track(next_id.fetch_add(1, Ordering::Relaxed), track),
                priority,
            }));
        self.items.append(&mut tail);
    }
}

fn move_item<T>(items: &mut VecDeque<T>, from: usize, to: usize) -> usize {
    if from == to || from + 1 == to {
        return from;
    }
    let item = items.remove(from).expect("item was located before moving");
    let position = to - usize::from(from < to);
    items.insert(position, item);
    position
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlaylistContinuation;
    use crate::playback_service::PlaylistBatch;
    use crate::playback_service::tests::fixture_track;
    use std::sync::Arc;
    use tokio::sync::Notify;

    fn entry(id: u64) -> PlaybackEntry {
        PlaybackEntry::new(id, format!("{id:011}"))
    }

    #[test]
    fn a_priority_track_moved_manually_loses_its_priority() {
        let mut queue = PendingQueue::default();
        queue.push_back(entry(1));
        queue.push_front(entry(2));
        queue.set_shuffle(true);
        queue.update_shuffle();
        assert_eq!(queue.entries().next(), Some(&entry(2)));
        assert!(queue.move_before(2, None));
        assert_eq!(
            queue.entries().cloned().collect::<Vec<_>>(),
            [entry(1), entry(2)]
        );
        assert!(
            matches!(&queue.items[1], PendingItem::Track { entry: moved, priority: None } if moved.id == 2)
        );
    }

    #[test]
    fn shuffle_preserves_occurrences_and_restores_unplayed_order() {
        let mut queue = PendingQueue::default();
        for id in 0..8 {
            queue.push_back(PlaybackEntry::new(id, entry(0).video_id));
        }
        queue.set_shuffle(true);
        queue.update_shuffle();
        assert!(queue.shuffle_enabled());
        let shuffled: Vec<_> = queue.entries().map(|entry| entry.id).collect();
        assert_eq!(shuffled.iter().copied().collect::<HashSet<_>>().len(), 8);
        let taken = queue.pop_front().unwrap();
        assert_eq!(taken.id, shuffled[0]);
        let staged = queue.reserve_next().unwrap();
        assert!(!queue.entries().any(|entry| entry.id == staged.id));
        queue.release_reservation();
        queue.set_shuffle(false);
        assert_eq!(
            queue.entries().map(|entry| entry.id).collect::<Vec<_>>(),
            (0..8).filter(|id| *id != taken.id).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn shuffle_materializes_a_distant_playlist_and_respects_explicit_priority() {
        let ids = AtomicU64::new(20);
        let mut queue = PendingQueue::default();
        for id in 0..12 {
            queue.push_back(entry(id));
        }
        queue.push_playlist(
            "PLqueued".into(),
            Arc::new(|_| {
                Box::pin(async {
                    Ok(PlaylistBatch {
                        tracks: vec![fixture_track(&entry(99).video_id)],
                        continuation: None,
                    })
                })
            }),
        );
        queue.set_shuffle(true);
        assert!(queue.shuffle_preparing());
        assert!(queue.pop_front().is_none());
        queue.push_front(entry(100));
        assert_eq!(queue.pop_front(), Some(entry(100)));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while queue.shuffle_preparing() {
                assert!(queue.poll(&ids).await.is_none());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        queue.update_shuffle();
        queue.push_front(entry(101));
        assert_eq!(queue.reserve_next(), Some(entry(101)));
        queue.finish_reservation();
        assert!(!queue.contains(101));
        assert!(queue.entries().any(|entry| entry.id == 20));
    }

    #[tokio::test]
    async fn playlist_holds_its_queue_position_across_pages() {
        let ids = AtomicU64::new(20);
        let mut queue = PendingQueue::default();
        let loader: PlaylistLoader = Arc::new(|request| {
            Box::pin(async move {
                let continuation = match request {
                    PlaylistRequest::First(_) => Some(PlaylistContinuation("next".into())),
                    PlaylistRequest::Next(_) => None,
                };
                Ok(PlaylistBatch {
                    tracks: vec![fixture_track(&entry(0).video_id)],
                    continuation,
                })
            })
        });
        queue.push_playlist("PLfirst".into(), loader);
        queue.push_back(entry(3));
        assert!(queue.pop_front().is_none());

        for expected in [20, 21] {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    assert!(queue.poll(&ids).await.is_none());
                    if let Some(track) = queue.pop_front() {
                        assert_eq!(track.id, expected);
                        assert_eq!(track.video_id, entry(0).video_id);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(queue.pop_front(), Some(entry(3)));
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn cancel_preserves_the_request_and_later_queue_items() {
        let ids = AtomicU64::new(20);
        let mut queue = PendingQueue::default();
        let started = Arc::new(Notify::new());
        let loader: PlaylistLoader = {
            let started = started.clone();
            Arc::new(move |request| {
                let started = started.clone();
                Box::pin(async move {
                    assert!(matches!(request, PlaylistRequest::First(id) if id == "PLcancel"));
                    started.notify_one();
                    std::future::pending().await
                })
            })
        };
        queue.push_playlist("PLcancel".into(), loader);
        queue.push_back(entry(3));
        assert!(queue.poll(&ids).await.is_none());
        started.notified().await;
        queue.cancel_loads();
        assert!(queue.pop_front().is_none());
        assert_eq!(queue.playlist_ids().collect::<Vec<_>>(), ["PLcancel"]);
        assert_eq!(queue.entries().cloned().collect::<Vec<_>>(), [entry(3)]);
        assert!(queue.poll(&ids).await.is_none());
        started.notified().await;
    }

    #[tokio::test]
    async fn a_repeated_cursor_does_not_block_the_rest_of_the_queue() {
        let ids = AtomicU64::new(20);
        let mut queue = PendingQueue::default();
        let loader: PlaylistLoader = Arc::new(|_| {
            Box::pin(async {
                Ok(PlaylistBatch {
                    tracks: vec![fixture_track(&entry(0).video_id)],
                    continuation: Some(PlaylistContinuation("loop".into())),
                })
            })
        });
        queue.push_playlist("PLcycle".into(), loader);
        queue.push_back(entry(3));
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(error) = queue.poll(&ids).await {
                    break error;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(error.0, "PLcycle");
        assert_eq!(queue.pop_front().unwrap().id, 20);
        assert_eq!(queue.pop_front().unwrap().id, 21);
        assert_eq!(queue.pop_front(), Some(entry(3)));
    }

    #[tokio::test]
    async fn a_playlist_without_any_playable_track_reports_a_failure() {
        let ids = AtomicU64::new(20);
        let mut queue = PendingQueue::default();
        let loader: PlaylistLoader = Arc::new(|request| {
            Box::pin(async move {
                Ok(PlaylistBatch {
                    tracks: vec![fixture_track("invalid")],
                    continuation: match request {
                        PlaylistRequest::First(_) => Some(PlaylistContinuation("next".into())),
                        PlaylistRequest::Next(_) => None,
                    },
                })
            })
        });
        queue.push_playlist("PLempty".into(), loader);
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(error) = queue.poll(&ids).await {
                    break Some(error);
                }
                if queue.is_empty() {
                    break None;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(error.unwrap().0, "PLempty");
        assert!(queue.is_empty());
    }
}
