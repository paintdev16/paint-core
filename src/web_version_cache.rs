use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const SCHEMA_VERSION: u32 = 1;
const MAX_FILE_BYTES: usize = 1024;
const TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    schema_version: u32,
    saved_at: Duration,
    client_version: String,
}

pub(crate) fn default_path() -> Option<PathBuf> {
    let directory = env_directory("PAINT_CORE_CACHE_DIR")
        .or_else(|| user_cache_directory().map(|directory| directory.join("paint-core")))?;
    Some(directory.join("web-client-version.json"))
}

fn env_directory(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(windows)]
fn user_cache_directory() -> Option<PathBuf> {
    env_directory("LOCALAPPDATA").filter(|directory| directory.is_absolute())
}

#[cfg(not(windows))]
fn user_cache_directory() -> Option<PathBuf> {
    env_directory("XDG_CACHE_HOME")
        .filter(|directory| directory.is_absolute())
        .or_else(|| {
            env_directory("HOME")
                .filter(|directory| directory.is_absolute())
                .map(|home| home.join(".cache"))
        })
}

pub(crate) fn load(path: &Path) -> Option<String> {
    load_at(path, SystemTime::now())
}

pub(crate) fn save(path: &Path, version: &str) -> io::Result<()> {
    save_at(path, version, SystemTime::now())
}

fn load_at(path: &Path, now: SystemTime) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_FILE_BYTES {
        return None;
    }

    let entry: Entry = serde_json::from_slice(&bytes).ok()?;
    let age = now
        .duration_since(UNIX_EPOCH)
        .ok()?
        .checked_sub(entry.saved_at)?;
    if entry.schema_version != SCHEMA_VERSION || age >= TTL || !valid_version(&entry.client_version)
    {
        return None;
    }
    Some(entry.client_version)
}

fn save_at(path: &Path, version: &str, now: SystemTime) -> io::Result<()> {
    if !valid_version(version) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid web client version",
        ));
    }

    let saved_at = now.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(&Entry {
        schema_version: SCHEMA_VERSION,
        saved_at,
        client_version: version.to_owned(),
    })?;

    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let temporary = directory.join(format!(
            ".web-client-version-{}-{}-{}.tmp",
            std::process::id(),
            saved_at.as_nanos(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match File::create_new(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn valid_version(version: &str) -> bool {
    (1..=128).contains(&version.len())
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let parent = std::env::temp_dir();
            loop {
                let path = parent.join(format!(
                    "paint-core-web-cache-{}-{}",
                    std::process::id(),
                    SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("could not create test directory: {error}"),
                }
            }
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cached_version_expires_after_thirty_minutes() {
        let directory = TestDirectory::new();
        let path = directory.0.join("missing").join("version.json");
        let now = UNIX_EPOCH + Duration::from_secs(9000);

        assert_eq!(load_at(&path, now), None);
        save_at(&path, "1.20261203.01.00", now).unwrap();
        assert_eq!(
            load_at(&path, now + Duration::from_secs(1799)),
            Some("1.20261203.01.00".to_owned())
        );
        assert_eq!(load_at(&path, now + Duration::from_secs(1800)), None);
        assert_eq!(load_at(&path, now - Duration::from_secs(1)), None);
    }

    #[test]
    fn invalid_and_oversized_entries_are_cache_misses() {
        let directory = TestDirectory::new();
        let path = directory.0.join("version.json");
        let now = UNIX_EPOCH + Duration::from_secs(9000);
        for contents in [
            r#"{"schema_version":1"#.into(),
            r#"{"schema_version":2,"saved_at":{"secs":9000,"nanos":0},"client_version":"1.0"}"#
                .into(),
            r#"{"schema_version":1,"saved_at":{"secs":9000,"nanos":0},"client_version":"bad version"}"#
                .into(),
            r#"{"schema_version":1,"saved_at":{"secs":9000,"nanos":0},"client_version":"1.0","visitor_id":"private"}"#
                .into(),
            format!(
                r#"{{"schema_version":1,"saved_at":{{"secs":9000,"nanos":0}},"client_version":"1.0"}}{}"#,
                " ".repeat(1024)
            ),
        ] {
            std::fs::write(&path, contents).unwrap();
            assert_eq!(load_at(&path, now), None);
        }
    }

    #[test]
    fn save_replaces_the_version_and_rejects_invalid_input() {
        let directory = TestDirectory::new();
        let path = directory.0.join("version.json");
        let now = UNIX_EPOCH + Duration::from_secs(9000);

        save_at(&path, "old", now).unwrap();
        save_at(&path, "new_1-2.0", now).unwrap();
        for version in ["", "1.0\n", "é", &"a".repeat(129)] {
            let error = save_at(&path, version, now).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }

        assert_eq!(load_at(&path, now), Some("new_1-2.0".to_owned()));
        let contents: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            contents,
            serde_json::json!({
                "schema_version": 1,
                "saved_at": {"secs": 9000, "nanos": 0},
                "client_version": "new_1-2.0"
            })
        );
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 1);
    }
}
