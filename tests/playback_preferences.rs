#![cfg(feature = "local-playback")]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use paint_core::session::{PlaybackPreferences, PreferencesFileError, RepeatMode};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "paint-core-preferences-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn saves_and_replaces_a_validated_versioned_preferences_file() {
    let directory = TestDirectory::new();
    let path = directory.0.join("playback.json");
    assert_eq!(PlaybackPreferences::load_from_file(&path).unwrap(), None);
    let mut preferences = PlaybackPreferences::default();
    preferences.save_to_file(&path).unwrap();
    preferences.volume = 0.4;
    preferences.repeat_mode = RepeatMode::Queue;
    preferences.save_to_file(&path).unwrap();
    assert_eq!(
        PlaybackPreferences::load_from_file(&path).unwrap(),
        Some(preferences)
    );
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], 1);

    let invalid = PlaybackPreferences {
        volume: f32::NAN,
        ..preferences
    };
    assert!(matches!(
        invalid.save_to_file(&path),
        Err(PreferencesFileError::Invalid(_))
    ));
    assert_eq!(
        PlaybackPreferences::load_from_file(&path).unwrap(),
        Some(preferences)
    );
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn reads_legacy_files_and_reports_corrupted_oversized_or_newer_files() {
    let directory = TestDirectory::new();
    let path = directory.0.join("playback.json");
    fs::write(&path, br#"{"volume":0.5}"#).unwrap();
    let legacy = PlaybackPreferences::load_from_file(&path).unwrap().unwrap();
    assert_eq!(legacy.volume, 0.5);
    legacy.save_to_file(&path).unwrap();
    let migrated: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(migrated["version"], 1);
    fs::write(&path, br#"{"version":1}"#).unwrap();
    assert!(matches!(
        PlaybackPreferences::load_from_file(&path),
        Err(PreferencesFileError::Json(_))
    ));
    fs::write(&path, vec![b' '; 32 * 1024]).unwrap();
    assert!(matches!(
        PlaybackPreferences::load_from_file(&path),
        Err(PreferencesFileError::TooLarge)
    ));
    assert!(matches!(
        legacy.save_to_file(&path),
        Err(PreferencesFileError::TooLarge)
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), 32 * 1024);

    let newer = br#"{"version":2,"preferences":{}}"#;
    fs::write(&path, newer).unwrap();
    assert!(matches!(
        PlaybackPreferences::load_from_file(&path),
        Err(PreferencesFileError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        PlaybackPreferences::default().save_to_file(&path),
        Err(PreferencesFileError::UnsupportedVersion(2))
    ));
    assert_eq!(fs::read(&path).unwrap(), newer);
}
