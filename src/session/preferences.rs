use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use super::{AudioSettings, EqualizerSettings, LocalPlaybackError, RepeatMode};

const FILE_VERSION: u32 = 1;
const MAX_FILE_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PreferencesFileError {
    #[error("no se pudo acceder al archivo de preferencias")]
    Io(#[from] io::Error),
    #[error("el JSON de preferencias tiene un formato inválido")]
    Json(#[from] serde_json::Error),
    #[error("el archivo de preferencias supera 16 KiB")]
    TooLarge,
    #[error("la versión {0} del archivo de preferencias es incompatible")]
    UnsupportedVersion(u32),
    #[error("el archivo contiene preferencias inválidas · {0}")]
    Invalid(#[from] LocalPlaybackError),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredPreferences {
    version: u32,
    preferences: PlaybackPreferences,
}

/// User-adjustable playback settings that can be serialized by the application.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PlaybackPreferences {
    pub volume: f32,
    pub speed: f32,
    pub preserve_pitch: bool,
    pub normalize_loudness: bool,
    pub equalizer: EqualizerSettings,
    pub repeat_mode: RepeatMode,
    pub shuffle: bool,
    pub auto_prefetch: bool,
}

impl Default for PlaybackPreferences {
    fn default() -> Self {
        Self {
            volume: 1.0,
            speed: 1.0,
            preserve_pitch: false,
            normalize_loudness: false,
            equalizer: EqualizerSettings::default(),
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            auto_prefetch: false,
        }
    }
}

impl PlaybackPreferences {
    /// Loads versioned preferences or a JSON object exported directly from `PlaybackPreferences`.
    /// Returns `None` if the file does not exist.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Option<Self>, PreferencesFileError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(PreferencesFileError::TooLarge);
        }
        let document: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes)?;
        if let Some(version) = document.get("version") {
            let version = serde_json::from_value::<u32>(version.clone())?;
            if version != FILE_VERSION {
                return Err(PreferencesFileError::UnsupportedVersion(version));
            }
        }
        let versioned = document.contains_key("version") || document.contains_key("preferences");
        let document = serde_json::Value::Object(document);
        let preferences: Self = if versioned {
            serde_json::from_value::<StoredPreferences>(document)?.preferences
        } else {
            serde_json::from_value(document)?
        };
        preferences.validate()?;
        Ok(Some(preferences))
    }

    /// Saves validated preferences by replacing the destination with a complete file.
    /// The parent directory must exist. An incompatible version is preserved.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), PreferencesFileError> {
        self.validate()?;
        let path = path.as_ref();
        if let Err(
            error @ (PreferencesFileError::UnsupportedVersion(_)
            | PreferencesFileError::TooLarge
            | PreferencesFileError::Io(_)),
        ) = Self::load_from_file(path)
        {
            return Err(error);
        }
        let bytes = serde_json::to_vec_pretty(&StoredPreferences {
            version: FILE_VERSION,
            preferences: *self,
        })?;
        write_atomic(path, &bytes)?;
        Ok(())
    }

    fn validate(self) -> Result<(), LocalPlaybackError> {
        self.equalizer.validate()?;
        self.audio().validate()
    }

    pub(super) fn audio(self) -> AudioSettings {
        AudioSettings {
            volume: self.volume,
            speed: self.speed,
            preserve_pitch: self.preserve_pitch,
            normalize_loudness: self.normalize_loudness,
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temporary = directory.join(format!(
        ".paint-core-preferences-{:016x}.tmp",
        rand::random::<u64>()
    ));
    let mut file = File::create_new(&temporary)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);

    let result = written.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
