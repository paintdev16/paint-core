use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::Track;

const VERSION: u32 = 1;
const MIN_BYTES: usize = 128;

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    pub query: String,
    pub filter: String,
    pub tracks: Vec<Track>,
    pub saved_at: Duration,
}

#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Deserialize)]
struct Snapshot {
    scope: String,
    entries: Vec<Record>,
}

pub(crate) struct Disk {
    directory: PathBuf,
    limit: usize,
    scope: String,
    _lock: File,
}

impl Disk {
    pub(crate) fn open(
        directory: &Path,
        limit: NonZeroUsize,
        context: [&str; 4],
        visitor: Option<&str>,
    ) -> io::Result<Self> {
        if limit.get() < MIN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "la caché requiere al menos 128 bytes",
            ));
        }
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("catalog.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        remove_if_present(&directory.join("catalog.tmp"))?;

        let mut digest = Context::new(&SHA256);
        for part in context.into_iter().chain(visitor) {
            digest.update(&(part.len() as u64).to_le_bytes());
            digest.update(part.as_bytes());
        }
        let scope = digest
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            directory,
            limit: limit.get(),
            scope,
            _lock: lock,
        })
    }

    pub(super) fn load(&self) -> io::Result<Vec<Record>> {
        let file = match File::open(self.directory.join("catalog.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take((self.limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        let Ok(version) = serde_json::from_slice::<Version>(&bytes) else {
            return Ok(Vec::new());
        };
        if version.version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "versión de caché del catálogo incompatible",
            ));
        }
        if bytes.len() > self.limit {
            return Ok(Vec::new());
        }
        let snapshot = serde_json::from_slice::<Snapshot>(&bytes).ok();
        Ok(snapshot
            .filter(|snapshot| snapshot.scope == self.scope)
            .map_or_else(Vec::new, |snapshot| snapshot.entries))
    }

    pub(super) fn save<'a>(&self, records: impl Iterator<Item = &'a Record>) -> io::Result<()> {
        let mut bytes = format!(
            r#"{{"version":{VERSION},"scope":"{}","entries":["#,
            self.scope
        )
        .into_bytes();
        // Write the newest entries first, reserving room for the closing delimiters.
        let header_len = bytes.len();
        for record in records {
            let offset = bytes.len();
            if offset > header_len {
                bytes.push(b',');
            }
            let mut writer = BoundedWriter {
                bytes: &mut bytes,
                limit: self.limit - 2,
            };
            if serde_json::to_writer(&mut writer, record).is_err() {
                bytes.truncate(offset);
            }
        }
        bytes.extend_from_slice(b"]}");

        let temporary = self.directory.join("catalog.tmp");
        remove_if_present(&temporary)?;
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, self.directory.join("catalog.json"))
        })();
        if result.is_err() {
            let _ = remove_if_present(&temporary);
        }
        result
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        remove_if_present(&self.directory.join("catalog.json"))
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

struct BoundedWriter<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
}

impl Write for BoundedWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
