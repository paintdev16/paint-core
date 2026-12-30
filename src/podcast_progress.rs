use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_STORE_BYTES: u64 = 16 * 1024 * 1024;

/// Locally persisted resume state for one podcast episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PodcastEpisodeProgress {
    pub episode_id: String,
    pub position_seconds: u32,
    pub duration_seconds: Option<u32>,
    pub completed: bool,
    pub updated_at_unix: u64,
}

/// Small JSON-backed resume store. The caller chooses and protects the file path.
pub struct PodcastProgressStore {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, PodcastEpisodeProgress>>,
}

impl PodcastProgressStore {
    /// Opens an existing progress file or creates an empty store at `path`.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_owned();
        let entries = match fs::metadata(&path) {
            Ok(metadata) if metadata.len() > MAX_STORE_BYTES => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "el archivo de progreso supera 16 MiB",
                ));
            }
            Ok(_) => {
                let bytes = fs::read(&path)?;
                serde_json::from_slice(&bytes).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    /// Returns a snapshot of one episode's last saved position.
    pub fn get(&self, episode_id: &str) -> Option<PodcastEpisodeProgress> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(episode_id)
            .cloned()
    }

    /// Returns all saved resume positions, ordered by episode ID.
    pub fn entries(&self) -> Vec<PodcastEpisodeProgress> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Saves a resume position and persists it immediately.
    pub fn record(
        &self,
        episode_id: &str,
        position_seconds: u32,
        duration_seconds: Option<u32>,
    ) -> io::Result<PodcastEpisodeProgress> {
        if episode_id.trim().is_empty()
            || episode_id.len() > 512
            || episode_id.chars().any(char::is_control)
            || duration_seconds.is_some_and(|duration| position_seconds > duration)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "el ID o la posición del episodio no son válidos",
            ));
        }

        let progress = PodcastEpisodeProgress {
            episode_id: episode_id.to_owned(),
            position_seconds,
            duration_seconds,
            completed: duration_seconds
                .is_some_and(|duration| duration > 0 && position_seconds >= duration),
            updated_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = entries.insert(episode_id.to_owned(), progress.clone());
        if let Err(error) = self.persist(&entries) {
            if let Some(old) = old {
                entries.insert(episode_id.to_owned(), old);
            } else {
                entries.remove(episode_id);
            }
            return Err(error);
        }
        Ok(progress)
    }

    /// Removes a saved position. Returns whether an entry was present.
    pub fn remove(&self, episode_id: &str) -> io::Result<bool> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(old) = entries.remove(episode_id) else {
            return Ok(false);
        };
        if let Err(error) = self.persist(&entries) {
            entries.insert(episode_id.to_owned(), old);
            return Err(error);
        }
        Ok(true)
    }

    fn persist(&self, entries: &BTreeMap<String, PodcastEpisodeProgress>) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(entries).map_err(|error| io::Error::other(error.to_string()))?;
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent)?;
        }
        if let Some(name) = self.path.file_name() {
            let temporary = self
                .path
                .with_file_name(format!("{}.tmp", name.to_string_lossy()));
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            if cfg!(windows) && self.path.exists() {
                fs::remove_file(&self.path)?;
            }
            fs::rename(temporary, &self.path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "la ruta de progreso debe incluir un nombre de archivo",
            ));
        }
        Ok(())
    }
}

impl std::fmt::Debug for PodcastProgressStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PodcastProgressStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
